# Contributing to SQLvanta

Bug reports, ideas, documentation and code are all welcome.

- **Questions and ideas:** [Discussions](https://github.com/senthilnasa/sqlvanta/discussions)
- **Bugs and requests:** [Issues](https://github.com/senthilnasa/sqlvanta/issues). Leave out passwords, host names and private data.
- **Security problems:** report them privately, see [SECURITY.md](SECURITY.md).

Please follow the [code of conduct](CODE_OF_CONDUCT.md).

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

## Translating

The interface is available in English, Spanish, French, German, Portuguese (Brazil), Hindi and Tamil. **Native speakers
have not reviewed the translations yet, so corrections are very welcome**, as an issue or a pull request.

- Each language is one file in [`crates/sqlvanta-app/lang`](crates/sqlvanta-app/lang). The key is the English text exactly as
  it is in the source; keep `{placeholders}`, line breaks, keyboard shortcuts, SQL keywords and product names as they are.
- A counted text has two forms: `{"one": "{n} row", "other": "{n} rows"}`, under the English plural.
- Use the words of the [glossary](crates/sqlvanta-app/lang/GLOSSARY.md).
- List what is missing: `cargo test -p sqlvanta untranslated -- --ignored --nocapture`
- `cargo test -p sqlvanta` fails on a key that no longer exists, a repeated key or placeholders that do not match.

In code, write `tr("Save")`, `tr!("Saved {name}", name = name)` or `trn!("{n} row", "{n} rows", n)`, and `mark("Save")` for a
text in a constant that is translated where it is shown. Do not translate a text that is stored, compared or used as a
widget id (give the widget an `id` of its own). A new language also needs its entry in `LANGUAGES` in `src/i18n.rs`, and
fonts that can draw it.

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
