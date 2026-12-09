# Wasmtime cache dependency backport

Source: crates.io `wasmtime-internal-cache` 48.0.11, SHA-256
`7e9f21d120dff5e8ad4adbdeebc6c71a9a51aa3db3d0ea30a95d4e101fe1c484`.
The upstream source, tests and license are retained; its standalone lockfile is omitted.

The only upstream manifest change raises `zstd` from 0.13.0 to 0.14.3.
This selects the patched compression implementation without changing Wasmtime
48.0.11, extension contracts, or disabling the persistent compilation cache.

This addresses the dependency audit for RUSTSEC-2026-0391, RUSTSEC-2026-0398,
RUSTSEC-2026-0403 and RUSTSEC-2026-0410. The app lockfile pins the resolved
compression versions. No advisory suppression is used.

Remove this patch when an adopted upstream Wasmtime cache release uses the
patched compression dependency. Compare updates against the recorded archive.
