# Vapor Developer Environment

Vapor owns and reconciles the tools that form its declared Developer
capabilities. A tool is Vapor-managed only when Vapor has a clear acquisition,
versioning, activation, repair, and removal contract for it.

## Role requirements

The `Developer` role requires compatible system Git, the pinned Rust/Cargo
toolchain, Rust Analyzer/components, both supported Rust targets, both
cross-linker toolsets, the pinned managed Tracy profiler, Tracy's saved-trace
analysis utility, and managed SteamCMD. Developer setup is mandatory; the
Installer does not offer a partial or skipped toolset.

Git is a host prerequisite, not part of Vapor's toolchain. Vapor finds Git on
`PATH`, runs its version check, and requires version 2.30.0 or newer. When no
compatible executable is available, setup stops before installing Developer
tools and tells the user to install Git system-wide through the operating
system's package manager. Vapor does not download, build, activate, upgrade,
or remove Git. Any system package installation and later removal remain the
operator's responsibility.

Core bootstraps Rustup into Vapor's managed data when it is absent or unusable,
then installs the pinned toolchain with explicit Vapor-owned `RUSTUP_HOME` and
`CARGO_HOME`. A Rustup executable found only on `PATH` is not adopted as the
Developer toolchain; readiness requires the managed executable.

Tracy is a separate process, so its executable is selected for the native host
platform rather than Vapor's application ABI. On Windows, both MSVC and
GnuLLVM Vapor builds use the managed native MSVC Tracy profiler and CSV
exporter. The signed upstream license notice is installed with the profiler.

For Linux package builds, Vapor manages Zig and a target-normalizing compiler
wrapper. For Windows GNU builds, it manages the matching UCRT LLVM-MinGW
compiler, archiver, and runtime. These tools and Rustup state are owned by the
Vapor installation. Player installations remain free of these authoring tools.

Promotion reconciles the complete Developer capability set before persisting
the higher role. Demotion is non-destructive and preserves installed tooling.

## Reconciliation ownership

`BuildToolchain::reconcile` owns build-only capabilities: the pinned,
Vapor-managed Rust/Cargo toolchain, its declared targets, and both managed
cross-linker toolsets. `vapor-installer toolchain install` uses this operation
without changing the installed role or acquiring Git, SteamCMD, or Tracy.
Rustup's shared installation command also installs Rust Analyzer, but
build-toolchain readiness does not depend on it; the Developer role does.

Action workflow tier does not itself grant or require the full Developer role.
Release-build actions declare the managed build toolchain as their
prerequisite, so release builders can use Vapor's build-only reconciliation
while remaining in the Player role. Source authoring, workspace configuration,
and other Developer features continue to require the complete Developer role
and its separately reconciled tools.

`DeveloperEnvironment::reconcile` checks for system Git first, then composes
the managed build toolchain with managed SteamCMD and Tracy. Role promotion and
broad `vapor installation repair` use this complete operation, and persist the
higher role only after the full capability set is ready. The standalone
Installer's `dev-env install` reaches the same Core reconciler after preparing
Player prerequisites; it writes its ready receipt only after reconciliation
succeeds. Thus source and installed Installer entry points share capability
ownership and readiness rules.

## Consumption

Consumers do not install tools implicitly. `vapor toolchain cargo` executes the
managed Cargo toolchain, `vapor toolchain tracy` launches managed Tracy,
Devtools uses managed Tracy analysis for reports, and `vapor run --profiling`
only runs the profiling configuration. Git operations use the compatible
system Git selected during the operation.

If a required managed tool disappears, diagnosis reports the Developer
environment as degraded and repair restores the declared state. If system Git
is missing or no longer compatible, repair reports the system package-manager
install guidance and leaves host package changes to the operator.
