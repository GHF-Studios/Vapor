
## Workspace and Windows-target verification — 2026-12-11

The complete Vapor Rust workspace test suite passes on Linux, and
`cargo fmt --all -- --check` passes. A Windows GNU target check of
`vapor_product_layout` and `vapor_core` also passes when given the already
managed Vapor LLVM-MinGW compiler. The first attempt intentionally exposed
that the ad hoc shell lacked that managed compiler; no system package was
installed or modified. The second attempt used the Vapor-managed compiler and
completed successfully.

All generated Cargo output remained on the existing HDD target. It is about
17 GiB; the HDD has about 913 GiB free and the main filesystem about 75 GiB
free. No clean target was created or old build output deleted.
