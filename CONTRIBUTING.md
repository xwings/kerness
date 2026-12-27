# Contributing

The most useful things to hear about are harnesses. One that did a real job for you may
belong under [`examples/`](examples/README.md). One that you wanted to write and could not
is an [issue](https://github.com/xwings/kerness/issues/new/choose) worth more than any
list of features: it says what is missing, and why.

For anything larger than a fix, open an issue first, so that nobody writes something
that then does not fit.

## Setting up

You need Rust 1.88 or later. This runs a whole session without a key or a network:

```sh
git clone https://github.com/xwings/kerness
cd kerness
cargo run -p kerness --example offline_debate
```

For the Python package, a virtual environment at the root:

```sh
python3 -m venv .venv
.venv/bin/pip install 'maturin>=1.7,<2.0' 'ruff>=0.16,<0.17'
(cd bindings/python && ../../.venv/bin/maturin develop --extras dev)
```

The last line builds the extension, so it has to be repeated after a change in Rust.

## How things are done here

- **Features are written in Rust**, in `crates/kerness`. The Python package only
  translates: it has classes to derive from, exceptions, and what the interpreter alone
  can do, such as reading the type hints of a function. Something that works only from
  Python is a defect.
- **What a file says is held to.** A key that the header accepts has to be checked, shown
  to a model or carried out somewhere. A key that is only stored is not accepted.
- **What is built in stays general.** A harness for one trade goes under `examples/`.
- **Every limit has a test that tries to get past it**, and a test is not made weaker to
  let a change through.
- **Errors say what to do.** Whoever reads one, a person or a model, should know what to
  try next.
- **The pages are tested.** `crates/kerness/tests/docs.rs` compares them with the code,
  and every program in them is run or compiled. A new key or option belongs into its page.

[`ARCHITECTURE.md`](ARCHITECTURE.md) says where things are and what each part promises. It
is written for coding agents as much as for people, and it is changed together with the
code that it describes.

## Before a pull request

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

.venv/bin/python -m pytest bindings/python/tests -q
.venv/bin/python -m kerness.selfcheck
.venv/bin/ruff check bindings/python
```

No test needs a key. They talk to servers on your own machine that they start
themselves, and they ignore the keys in your environment.

A change that people notice gets a line in the [changelog](CHANGELOG.md).

## Releasing

For maintainers. A tag builds the wheels and the source package, tries them, puts them
on PyPI, and attaches them to a draft release on GitHub:

1. Set the version in `Cargo.toml`, run `cargo check` for the lock file, and put the date
   into the changelog.
2. Merge that into `main`, and push the tag: `git tag v0.2.0 && git push origin v0.2.0`.
3. Read the draft release, and publish it.
4. Set the version to the next one with `-dev`.

This has to be set up once:

- On PyPI, a [trusted publisher](https://docs.pypi.org/trusted-publishers/) for the owner
  `xwings`, the repository `kerness`, the workflow `release.yml` and the environment
  `pypi`.
- On GitHub, an environment `pypi` that allows tags like `v*`. A rule for `main` does not
  cover tags.

The crate goes to crates.io by hand, with `cargo publish -p kerness --locked`. The head of
[`release.yml`](.github/workflows/release.yml) has the job that would do it.
