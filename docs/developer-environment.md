# Vapor Developer Environment

Vapor developer roles own a declared local tool capability set.

The rule is: feature commands consume developer capabilities; they do not invent
their own installation flows.

## Role ownership

The `Developer` role requires Vapor-managed Git, the pinned Rust/Cargo toolchain,
Rust Analyzer/components, both supported Rust targets, both cross-linker
toolsets, the pinned managed Tracy profiler, and Tracy's saved-trace analysis
utility. Developer setup is mandatory; the Installer does not offer a partial
or skipped toolset.

Core bootstraps Rustup into `Vapor User Data/tools/rustup/bin` when it is absent
or unusable, then installs the pinned toolchain with explicit Vapor-owned
`RUSTUP_HOME` and `CARGO_HOME`. A Rustup executable found only on `PATH` is not
adopted as Developer setup; readiness requires the managed executable.

Tracy is a separate process, so its executable is selected for the native host
platform rather than Vapor's application ABI. On Windows, both MSVC and
GnuLLVM Vapor builds use the managed native MSVC Tracy profiler and CSV exporter.
The signed upstream license notice is installed with the profiler.

For Linux package builds, Vapor manages Zig and a target-normalizing compiler
wrapper. For Windows GNU builds, it manages the matching UCRT LLVM-MinGW
compiler, archiver, and runtime. These tools and Rustup state are owned by the
Vapor installation. Player installations remain free of these authoring tools.

Git is resolved through the explicit Vapor provider boundary. When no working
provider is explicitly linked, Developer setup authenticates the stable release
manifest, downloads its signed Git payload, validates the archive and runtime,
then atomically activates it under `Vapor User Data/tools/git`. The archive
reader preserves contained hard links used by Git's command aliases; it rejects
symbolic links, traversal, and unsupported entry types. Git is not part of
Player setup or the replaceable Steam App Instance. The standalone Installer
checks this mandatory capability before downloading the larger Developer tool
bundle, so a missing signed Git asset fails early without leaving those costly
tools half-installed.

Promotion reconciles this complete set before persisting the higher role.
Demotion is non-destructive and preserves installed tooling.

## Reconciliation ownership

`BuildToolchain::reconcile` owns the build-only capabilities: the pinned,
Vapor-managed Rust/Cargo toolchain, its declared targets, and both managed
cross-linker toolsets. `vapor-installer toolchain install` uses this operation
without changing the installed role or acquiring Git, SteamCMD, or Tracy.
Rustup's shared installation command also installs Rust Analyzer, but
build-toolchain readiness does not depend on it; the Developer role does.

Action workflow tier does not itself grant or require the full Developer role.
Release-build actions declare the managed build toolchain as their prerequisite,
so release builders can use Vapor's build-only reconciliation while remaining
in the Player role. Source authoring, workspace configuration, and other
Developer features continue to require the complete Developer role and its
separately reconciled tools.

`DeveloperEnvironment::reconcile` composes the build toolchain with managed
Git, SteamCMD, and Tracy. Role promotion and broad `vapor installation repair`
use this complete operation, and persist the higher role only after the full
capability set is ready. The standalone Installer's `dev-env install` reaches
the same Core reconciler after preparing Player prerequisites; it writes its
ready receipt only after reconciliation succeeds. Thus source and installed
Installer entry points share capability ownership and readiness rules.

## Consumption

Consumers never install tools implicitly. `vapor toolchain cargo` executes the
managed Cargo toolchain, `vapor toolchain tracy` launches managed Tracy,
Devtools uses managed Tracy analysis for reports, and `vapor run --profiling`
only runs the profiling configuration.

If a required tool disappears, diagnosis reports the developer environment as
degraded and repair restores the declared state.
