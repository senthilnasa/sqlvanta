# winauth, patched

`winauth` 0.0.5 by Steffen Butzer, licensed MIT or Apache-2.0 (as its
manifest says), from <https://github.com/steffengy/winauth-rs>. SQL Server
sign-in with a Windows account uses it, through `tiberius`.

The only change to the published crate is in `Cargo.toml`: `rand` 0.8 instead
of 0.7, which is no longer fixed (RUSTSEC-2026-0097), and the examples and
their dev-dependencies are left out. The files under `src/` are untouched.

Remove this folder and the `[patch.crates-io]` entry in the workspace
`Cargo.toml` once a `winauth` release with a current `rand` is on crates.io
and `tiberius` takes it (upstream's main branch already has `rand` 0.8).
