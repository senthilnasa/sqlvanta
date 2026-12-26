# Contributing to SQLvanta

Bug reports, ideas, documentation and code are all welcome.

- **Questions and ideas:** [Discussions](https://github.com/senthilnasa/sqlvanta/discussions)
- **Bugs and requests:** [Issues](https://github.com/senthilnasa/sqlvanta/issues). Leave out passwords, host names and private data.

You can help without writing code: try SQLvanta with your database and report what breaks. Oracle from Windows or macOS,
sign-in with AWS, Google Cloud or Microsoft Entra ID, and Windows sign-in to SQL Server need testing most.

## Building

You need stable Rust 1.85 or newer ([rustup](https://rustup.rs)). Windows also needs the MSVC build tools, and Linux the usual
X11 or Wayland and OpenGL libraries.

```bash
git clone https://github.com/senthilnasa/sqlvanta.git
cd sqlvanta
cargo run -p sqlvanta                # desktop app
cargo run -p sqlvanta-cli -- --help  # command line
```

The crates are described under [Architecture](README.md#architecture). In short: `sqlvanta-core` has no interface code, and
`sqlvanta-app` never waits for a database on the interface thread.

## Before a pull request

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Tests that need a server are skipped without one. To run them, start the servers with `docker compose` and set the variables
listed under [Contributing](README.md#contributing) in the README.

- Talk about large changes in an issue first.
- Keep a pull request to one subject, and add a test for a fixed bug.
- Never build SQL from unquoted input, and keep passwords out of logs and error messages.
- CI runs `cargo audit`; an advisory is accepted only with its reason written beside it in `.github/workflows/build.yml`.
  `vendor/` holds the few library patches, each with a `PATCHED.md`.

Contributions are published under the [MIT license](LICENSE).
