# Shared Vapor Home Layout

## Intent

Put Vapor-owned files under one user-owned outer directory on every platform:
`~/Vapor` on Linux/macOS and `%USERPROFILE%\Vapor` on Windows. Keep source
checkouts at `sources/`; place Vapor-managed mutable state under the fixed
`user-data/` child. This reduces path-policy drift and shortens Windows build
paths while keeping authored source separate from disposable managed state.

## Goals

- Make the outer home and managed-data roots derive from the same user-home
  policy; the latter is always `<outer-home>/user-data` by default.
- Keep `VAPOR_HOME` scoped to the active immutable App Instance, not the outer
  home or the Superworkspace.
- Keep source registration, tools, toolchains, caches, logs, output, downloads,
  app releases, and Vapor-specific persistent state below `user-data/`.
- Keep source checkout paths under `<outer-home>/sources/` and never move them
  as part of this layout change.
- Make purge/reset remove the managed `user-data/` tree through its own checked
  ownership boundary, preserving `sources/` and unrelated outer-home entries.
- Keep an explicit `VAPOR_USER_DATA_ROOT` override for isolated tests and
  controlled child processes; normal installs infer the canonical root.

## Non-goals

- Moving or rewriting existing source checkouts.
- Making the outer Superworkspace itself a Vapor App Instance.
- Changing Steam product ownership or the Loo-Cast depot payload.
- Automatically installing Linux host dependencies or adding containers.
- Treating arbitrary nested paths as managed roots or weakening symlink checks.

## Selected approach

Use the existing user home as the shared parent and a fixed `user-data/` child
as the only managed mutable-data root. This preserves the current `~/Vapor`
Superworkspace identity and `sources/` tree, unlike relocating checkouts or
making AppData/XDG directories part of the home. A single shared Rust resolver
defines the default path; wrappers and generated environment scripts mirror
that fixed path because they run before the Rust CLI is available.

The Superworkspace and managed-data roots are allowed to have the exact
canonical parent/child relationship above. Source checkouts remain required to
be disjoint from `user-data/`. Managed-data purge treats these as separate
owned trees: it deletes only `user-data/`, preserving sources and unrelated
outer-home entries. The separately confirmed `erase-all` may delete
registered repositories through its existing explicit source-removal path,
then delete `user-data/` and any existing, explicitly listed legacy data or
settings roots from prior XDG/AppData layouts. Legacy roots are never used as
the new canonical root or silently merged into current data.

## Invariants

- Default Linux/macOS User Data: `<HOME>/Vapor/user-data`.
- Default Windows User Data: `<USERPROFILE>/Vapor/user-data`.
- `VAPOR_HOME` still identifies a marked active App Instance.
- `VAPOR_USER_DATA_ROOT`, when supplied, must be absolute and remains an
  explicit override for test/child-process isolation.
- No default state is created in XDG data/config/cache/state or AppData Local/
  Roaming locations.
- Managed-data purge cannot recurse through the outer home, `sources/`, or an
  arbitrary parent; symlink and identity validation remains enforced.
- Explicit erase-all still requires confirmation and reports registered source
  repositories and existing legacy data/configuration roots separately from
  the managed-data tree it removes.
- Generated Linux and Windows launch/activation scripts use the same
  `<user-home>/Vapor/user-data` path as the Rust resolver.

## Validation

Unit tests pin the Linux and Windows path policy, override handling, path
containment and symlink rejection, and erase preview/execution preserving
registered source repositories and unrelated outer-home entries. Generated
shell and PowerShell environment tests pin the same `user-data/` path. Run
focused Vapor tests and the Vapor SDK suite through Vapor-managed commands.
Fresh-install runtime validation remains a later release-candidate checkpoint.
