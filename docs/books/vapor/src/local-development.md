# Local Development

Local development uses the same Vapor content model as distribution, but keeps
editable source outside the installed app. This lets a developer build and run
source without replacing Steam-installed files or confusing a checkout with a
published release.

## Workspaces and the Superworkspace

A Vapor Workspace has its own `Workspace.vapor.toml`, Cargo workspace, and
registered projects. `source open PATH` selects it for a Shell session. A
Vapor Superworkspace is the developer's collection of repositories; it is a
place to discover, clone, and edit source, not a second semantic content
registry. Each installation has one absolute, user-selected Vapor root on any
mounted volume. The same relative layout is used on Linux and Windows:
`apps/vapor/releases/`, `bin/`, `sources/`, `tools/`, `cache/`, `targets/`,
`output/`, `config/`, `content/`, `data/state/`, `logs/`, and `tmp/`. Cargo and
Rustup homes, managed tools, downloads, extraction/staging work, and operational
temporary files also stay below the root. The selected path is recorded in
`Vapor-Root.toml`; Vapor does not infer a fresh root from HOME, XDG,
LocalAppData, or UserProfile and does not move existing data.

Vapor's canonical Superworkspace and its cloned first-party repositories live
under `<root>/sources`. A user may explicitly open another authored project
outside it; that project remains user-owned and is not included in the root's
move/restore guarantee. Host-owned dependencies and Steam-owned product
payloads remain outside by ownership; Vapor does not add itself to PATH,
profiles, registry, XDG, or home-directory locator files. A Steam/depot
launcher cannot discover a root on another drive merely by walking up from its
directory; its root handoff belongs to that product's integration. After
manually moving the whole root, `bin/vapor` resolves the moved root from its
own location. If that launcher is missing, use `vapor-installer app
ensure-launcher --root <absolute-path>` to validate the installation and
recreate it inside the root.

The new Linux storage volume is mounted read-write at `/mnt/storage_alpha` as
Btrfs. The selected Vapor root is `/mnt/storage_alpha/Vapor`; no existing
installation or source data has been migrated. Native
Windows fresh-install and move behavior remains unverified.

Open a repository directly when you know its path:

```text
source open /path/to/Loo-Cast
source status
metadata
```

When the same source is registered in more than one workspace, use its
repository identity and selected source context rather than relying on the
current directory to guess which project you meant.

## Managed development operations

Use Vapor Shell operations to format, check, test, build, and validate declared
Cargo workspaces. Vapor selects the pinned toolchain and root-local Cargo
directories. Generated artifacts are stored under the root's `output/` and
`targets/` areas, not inside the source repository. `clean` clears a selected
development cache while preserving release outputs, documentation, installed
content, and source. A source build is not evidence that the full root contract
works until its selected root, tool state, temporary/staging paths, and child
process environment all resolve beneath that same root.

An omitted target uses the workspace runtime matrix when it declares one.
Host-only output is an explicit fast path for local iteration. Do not use it as
proof that a release can run on every declared platform.

## Local content versus app-root publication

Use a local deploy or content roundtrip to exercise the source in an installed
app. This changes only the local test instance. A Steam app-root publication is
a separate release action with its own review, target validation, and explicit
confirmation. A Workshop content release is another separate operation tied to
the selected content artifact. Local success never implies that either remote
publication happened.

For application startup automation, use a checked-in
`resources/vapor/vapor-scripts/NAME.vapor` script. Repository build, test, and
packaging operations belong in `tasks/NAME.vapor` and run with
`vapor task run NAME --workspace PATH`. Both use the Vapor Shell grammar, so
automation follows the same typed operation path as an interactive session.

