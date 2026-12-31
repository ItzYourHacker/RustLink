# Contributing

## Report a bug

Open an issue with:

- what you did, what you expected and what happened
- the RustLink version (`GET /version`), your system and your client library
- the log lines around the problem

Remove passwords, tokens and cookies from logs first. For security problems, use [SECURITY.md](SECURITY.md) instead.

## Change the code

You need Rust, CMake and a C compiler. For anything larger than a small fix, open an issue first so we can agree on the idea.

Before you open a pull request, run:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

What we look for:

- One change per pull request, as small as it can be.
- A test that fails without your change.
- No `unsafe`, `unwrap`, `expect` or `panic!`. The lints refuse them.
- Names that explain the code, so it needs no comments.
- The Lavalink v4 API keeps working as documented. New fields are fine; changed or removed ones are not.

## Tell us about a client

Tried a library from the list in the README? Open an issue with its name, version and what worked, or change the table yourself.

## License of your work

By contributing, you agree that your code is licensed under GPL-3.0.
