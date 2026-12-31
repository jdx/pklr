# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

pklr is a pure Rust parser and evaluator for Apple's Pkl configuration language. It evaluates `.pkl` files to `serde_json::Value` with no external binary or CLI required.

## Commands

```bash
cargo build                                    # Build
cargo test                                     # Run all tests
cargo test --test pkl_features                 # Run feature tests only
cargo test --test integration                  # Run integration tests only
cargo test test_name                           # Run a single test by name
cargo clippy --all-targets -- -D warnings      # Lint (warnings are errors)
cargo fmt --check                              # Check formatting
cargo fmt                                      # Auto-format
scripts/conformance.py -v                      # Compare with the pkl CLI on Apple's snippet tests
mise run perf                                  # Instruction-counted benchmarks (tak.toml; needs valgrind for counts)
```

CI runs tests, clippy, and fmt check on all PRs. `perf-pr` compares the PR's instruction counts with its merge base on main (recorded by `perf`) and fails on a rise beyond `tak.toml`'s gate.

## Architecture

Classic three-stage interpreter: **Lexer → Parser → Evaluator**

```
Source (.pkl) → lexer.rs (tokens) → parser.rs (AST) → eval.rs (Value) → value.rs (JSON)
```

- **`src/lib.rs`** — Public API: `eval_to_json(path)` and `analyze_imports(path)`
- **`src/lexer.rs`** — Tokenizer. `TokenKind` enum with 80+ variants. Handles string literals (double-quoted, triple-quote multiline, custom delimiters `#"..."#`), number formats (decimal, hex, octal, binary), comments, all Pkl operators
- **`src/parser.rs`** — Builds AST from tokens, with the `Parser` struct and its shared helpers. Key types (in `parser/ast.rs`): `Module` (top-level file), `Entry` (property/generator/spread), `Expr` (all expression types), `Property` (named field with modifiers). The parser's methods live in `src/parser/`: `cursor.rs` (token access and errors), `decls.rs` (module members, classes, type aliases, methods), `objects.rs` (object bodies), `types.rs` (type annotations), `expr.rs` (expressions), `checks.rs` (duplicate, modifier and type alias cycle checks), and `imports.rs` (`collect_imports()`, fast import extraction without a full parse)
- **`src/eval.rs`** — The `Evaluator` struct and its module tree. Its methods live in `src/eval/` by concern: `setup.rs` (construction, configuration, host IO), `loading.rs` (finding, fetching and caching modules), `package.rs` (packages), `module.rs` (module bodies and the late-binding passes), `entries.rs` (properties and object entries), `amend.rs` (amending objects), `members.rs` (`super` and member reads), `listing.rs` and `mapping.rs`, `classes.rs` and `typecheck.rs` (classes, type aliases, type checks), `expr.rs` (expressions), `calls.rs` (functions, methods, lambdas, builtins), `converters.rs` (output converters), and `lambda_guard.rs` (const-local lambda guards). Two-pass evaluation: collects `local` variables first, then evaluates non-local entries. Recursion depth is capped at 32 on the caller's stack; an entry point that reaches the cap (or a stack-byte budget) runs again on a 256 MiB thread with a cap of 50000 and a stack-bytes guard (`src/stack.rs`). Built-in functions: `List()`, `Map()`, `Set()`. Supports string interpolation, lambda expressions, method calls on values, import/amends resolution, and null-safe access
- **`src/reader.rs`** and **`src/external_reader.rs`** — `ModuleReader` and `ResourceReader` for host URI schemes, and Pkl's external reader protocol (MessagePack over a child's stdio, `external-readers` feature). Reader modules load through virtual paths under `reader_root(scheme)` in `eval/loading.rs`, sharing the `modulepath:` machinery for relative imports, so a module's identity is its URI
- **`src/value.rs`** — `Value` enum (Null, Bool, Int, Float, String, Object, List). Uses `IndexMap` for ordered object keys. Converts to/from `serde_json::Value`
- **`src/error.rs`** — Error types using `jdx-err` for pretty diagnostics with source context

## Testing

- **`tests/integration.rs`** — Basic lexer/parser/evaluator tests
- **`tests/pkl_features.rs`** — Comprehensive feature tests by category (primitives, objects, operators, control flow, generators, type expressions)
- **`tests/fixtures/`** — Real-world `.pkl` files
- **`tests/readers.rs`** and **`tests/external_reader.rs`** — Custom-scheme readers; the latter is `harness = false` and runs itself as the reader process
- Helper functions: `eval(src)` returns `serde_json::Value`, `eval_fails(src)` returns error string, `lex_kinds(src)` returns token kinds
- Tests marked `#[ignore]` document unimplemented features
- `scripts/conformance.py` evaluates Apple's language snippet tests (apple/pkl at the tag matching `pkl --version`, pinned in `mise.toml`) with both pkl and pklr and compares the JSON. `--save base.json` before a change and `--compare base.json` after it lists files fixed and broken

## Releases

Never tag, publish or bump the version by hand. `start-release.yml` cuts `release/<version>` from the newest commit on `main` that passed CI, daily if a release is due (`communique.toml`) or by hand. `release-plz.yml` (the name is bound to crates.io's trusted publishing; it doesn't use release-plz) then tests that commit and calls communique's shared workflow, which writes the notes, waits for the maintainer in the environment `release`, publishes, and merges the release back with a merge commit.

- Other pull requests can merge meanwhile. They go into the next release.
- Never squash or rebase a release pull request, never force-push its branch, and never merge it by hand: the tag has to stay in `main`'s history.
- The version comes from the conventional commits that touch the crate (`version = "cargo"` in `communique.toml`). If a commit breaks the API without `!`, the release's `semver` check fails: close the release pull request, merge a commit that touches the crate and has `!`, and start a release again once CI has passed on `main`.
- If a check of the release fails, fix it on `main` and start the release again. If the version changes by that, close the old release pull request first. If publishing stops halfway, repeat the failed jobs of that run.

## Conventions

- No emoji in commits or code (per communique.toml)
- Conventional commits: communique works out the version and the changelog from them
- Dependencies: `fancy-regex` (pkl `Regex`, which needs backreferences and lookaround), `indexmap` (ordered maps), `md-5`, `sha1`, `sha2` (`String.md5`/`sha1`/`sha256`), `jdx-err` (error diagnostics), `rustc-hash` (fast hasher for evaluator scopes), `serde_json` (JSON output), `thiserror` (error derive)
- Property modifiers: `Local` affects evaluation. `const` is checked at parse time by `src/parser/validate.rs` (a const scope, such as a class body, type alias or `const` member, may read only `const` members), and `const`/`fixed` on a subclass's redeclared property must match its parent (`validate.rs` for in-module parents, `eval_class_def` for imported ones)

## Replies about fixes

When you reply to someone about a fix for a problem they reported, end the reply with this text, above any AI disclosure: "If this works for you, a 👍 is all we need. No need to write up what you tested or how the fix works. If something's still broken or you need something else, say so in the first line, and put any supporting detail in a `<details>` block." Don't list what you haven't tested unless the maintainer needs that person to check it.
