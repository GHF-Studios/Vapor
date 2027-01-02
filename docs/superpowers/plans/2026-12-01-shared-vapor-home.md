# Shared Vapor Home Implementation Plan

> **For agentic workers:** Follow this plan task by task; keep all Cargo work behind Vapor.

**Goal:** Put default Vapor-managed state in one `user-data/` child beneath the canonical `~/Vapor` or `%USERPROFILE%\Vapor` home, without moving or erasing source checkouts.

**Architecture:** `vapor_product_layout` owns the default path policy and explicit test override. Core source validation and erase planning model the outer home and its managed child as distinct ownership roots. Standalone wrappers and generated environment scripts mirror that policy.

**Tech Stack:** Rust, Vapor Core, Vapor Installer, Vapor SDK deploy scripts, shell and PowerShell launchers.

**Spec:** `docs/superpowers/specs/2026-12-01-shared-vapor-home-design.md`

## Global Constraints

- Outer home: `~/Vapor` on Linux/macOS and `%USERPROFILE%\Vapor` on Windows.
- Default managed data: `<outer-home>/user-data`.
- Keep existing source checkouts in `sources/`; do not move them.
- `VAPOR_HOME` continues to mean the marked active App Instance.
- Keep symlink checks and reject arbitrary root overlap.
- Clearing managed data alone never deletes source checkouts. Preserve the
  separately confirmed erase-all behavior that removes registered sources.
- Run Cargo only through the installed Vapor CLI/toolchain.

## Review Focus

- The canonical outer home is also the Superworkspace — allow only its fixed `user-data/` child while keeping sources outside that child.
- Managed-data purge must not recursively remove `~/Vapor` or any `sources/` repository.
- A symlink at the managed-data child or one of its ancestors must fail before deletion.
- Explicit relative `VAPOR_USER_DATA_ROOT` must be rejected; absolute isolated roots remain supported.
- Shell, PowerShell, Vapor Core, SDK activation, and Steam handoff must agree on the default root.

---

### Task 1: Central default path and product layout

**Files:** `Vapor/crates/vapor_product_layout/src/lib.rs`, its tests; Core installation tests.

- Change `user_data_root()` to infer `<user-home>/Vapor/user-data` on Linux/macOS and Windows. Honor only an absolute `VAPOR_USER_DATA_ROOT` override.
- Keep `StandaloneProductLayout` rooted below User Data, so immutable App Instances remain under `user-data/apps/vapor`.
- Test Windows profile fallback, Unix HOME derivation, XDG values no longer affecting the default, explicit absolute override, and relative override rejection.

### Task 2: Source identity and managed-data ownership

**Files:** `Vapor/crates/vapor_core/src/source.rs`, `installation.rs`, related source tests.

- Permit the canonical Superworkspace parent and its fixed `user-data/` child to coexist.
- Continue rejecting source checkouts inside `user-data/`, App Instances, symlink aliases, and arbitrary overlapping roots.
- Ensure fresh source registration remains `<outer-home>/sources`.

### Task 3: Erase and reset boundaries

**Files:** `Vapor/crates/vapor_core/src/uninstall.rs`, `Vapor-Installer/crates/vapor_installer/src/full_erase.rs`, relevant tests and CLI/UI copy.

- Make managed-data purge target only the marked `user-data/` tree.
- Keep `purge_user_data` confined to `user-data/`; keep explicit `erase-all` able to remove registered source repositories through its existing reported and confirmed path.
- Update preview/report labels and change preflight to validate the exact child boundary before any mutation.
- Add execution tests proving source files and neighboring entries survive while data is cleared; test refusal when roots/identity change after preview.

### Task 4: Path consumers and persisted anchor

**Files:** `resources/vapor/shell-scripts/{linux,windows}/vapor-launch.*`, `resources/vapor/tools/_shared/vapor_tools/discovery_paths.py`, `Vapor/crates/vapor_core/src/development.rs`, `Vapor/crates/vapor_sdk_core/src/workspace/deploy.rs`, client host/launcher integration as required.

- Replace duplicated XDG/AppData derivation with the approved `user-data/` convention in shell launch and generated environment scripts.
- Relocate the optional home discovery anchor under `user-data/state` or remove it if executable and explicit-root discovery already cover all supported paths; ensure uninstall/reset removes it with owned data.
- Test generated script values and ensure launched child processes inherit the same canonical data root.

### Task 5: Documentation and validation

**Files:** Installer README, CLI discovery docs, local-development docs, active standalone/provider spec and plan.

- Replace old XDG/LocalAppData location statements with the shared-home contract and clarify that sources are preserved by managed-data reset.
- Run focused tests and SDK tests through installed Vapor. Run `git diff --check`.
- Do not publish until local path and erase invariants pass. Then prepare the authorized fresh-install candidate; report any Windows runtime gate separately.
