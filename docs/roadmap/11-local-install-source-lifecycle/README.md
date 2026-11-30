# Local Installation And Source Lifecycle

This ledger captures the clean-machine workflow that must work before Vapor infrastructure is considered reconstructable.

## Ownership domains

1. **Steam App Instance** — replaceable product state: installed binaries, bootstrap executables, shipped metadata and resources.
2. **Vapor User Data** — persistent mutable/derived state: role, source configuration, managed toolchains, build outputs, deployment staging, IDE/provider state and caches.
3. **Canonical Superworkspace** — authored Git/source, created automatically at the single canonical user root and preserved independently of ordinary App uninstall/reinstall.

## Normal setup and current status

Vapor setup is an independent per-user product lifecycle. A Player installs,
updates, repairs, or removes Vapor without first installing Loo Cast through
Steam. Steam remains an optional Loo Cast distribution and launch path. The
Player path does not install Rust, Git, source checkouts, or Build Cache
artifacts.

Developer is a separate local role that is intended to provision the complete
Vapor-managed toolchain and source workspace. The standalone setup surface is
intended to own role changes and repair; source acquisition uses Vapor's
provider boundary. This path is not yet blank-machine complete: Vapor #4 still
gates distributable managed Git and source bootstrap. The current installed
release and candidate packages also have different levels of lifecycle
evidence; see Vapor-Client #3 for the published version and outstanding
Windows/Linux checks.

Build snapshots are an optional one-time seed for Developer setup and
ephemeral CI. Vapor-Client #12 owns the shared restore/build path, and Platform
#3 owns candidate orchestration. No supported snapshot is currently published
or proven reusable across machines. Ordinary Vapor-managed cold builds remain
the fallback, and initialized workspaces must not depend on Build Cache
availability.

## Source lifecycle

The canonical Superworkspace and all registered checkouts belong under the
Vapor home, separately from game and Steam directories. Git selection and
source operations belong behind Vapor's provider boundary; ambient PATH Git
does not satisfy clean Developer bootstrap. The concrete shell grammar is
documented in the current Vapor CLI guide. Do not treat examples in this older
roadmap as commands available in every installed release.

Source deletion remains distinct from ordinary Vapor removal. It must preserve
the established dirty/unpublished-source safety checks unless the user chooses
the explicit full-wipe operation.

## First-party selectors

- `loo-cast` → `Loo-Cast`
- `vapor-client` → `Vapor-Client`
- `vapor-platform-server` → `Vapor-Platform-Server`
- `vapor-all` → both Vapor operational roots
- `first-party-all` → all three

Registry data remains authoritative for acquisition URLs and checkout paths. Loo Cast is an ordinary content Workspace and therefore uses `Workspace.vapor.toml`; special operational/topology manifests stay in the same Vapor/TOML family but use repository-specific names where useful, including `App-Source.vapor.toml`, `Vapor-Standalone.toml`, and `Vapor-Platform-Server.vapor.toml`.

## Product and mutable-state boundary

Vapor's versioned application files, managed tools, source checkouts,
configuration, logs, build output, caches, and mutable state belong in Vapor's
canonical user-managed locations. The target Loo Cast Steam mount should
contain its game entrypoint and declared runtime payload only; current
installation cleanliness is not yet verified. Exact layout and release-level
evidence belong to Vapor-Client #3 and the standalone lifecycle design, rather
than this legacy layout sketch.

## Removal and blank-machine gates

Ordinary removal and explicit erase-all have separate data semantics: ordinary
removal preserves user data; erase-all targets only registered Vapor-owned
paths and preserves unrelated neighboring files. Verify the exact current
behavior against the standalone setup implementation before changing those
contracts.

The remaining Developer bootstrap limitation is managed-tool distribution,
especially Git and clean-machine source acquisition (Vapor #4). It is not a
Player install gate. Do not describe Developer setup as fully self-hosting
until the pinned managed Git payload clears its platform-specific source,
component, and redistribution gates and the blank-machine flow is verified.

## Execution ledger

- [x] Move mutable Rust/Cargo/build/Steam staging state outside the Steam App Instance.
- [x] Preserve ordinary uninstall vs explicit purge semantics.
- [ ] Publish the standalone setup path and verify its clean Windows/Linux
  install, update, repair, ordinary removal, and explicit erase-all flows
  (Vapor-Client #3).
- [ ] Complete managed Git distribution and blank-machine Developer source
  bootstrap on supported platforms (Vapor #4).
- [ ] Prove the optional shared signed Cargo snapshot for Developer setup and
  ephemeral CI, including measured cross-machine reuse and cold-build fallback
  (Vapor-Client #12; Platform #3).
- [ ] Keep Steam depot cleanliness and game launch verification owned by the
  Loo Cast distribution workstream; it is not a Vapor installation gate.
