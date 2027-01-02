# Project rules

Every card follows these rules. Keep this file under 60 lines and true: when a card changes a fact here, it changes
this file too.

## Stack
- Rust 2024 edition: cargo 1.99.1, rustc 1.99.1, clippy 0.1.99. The product targets Windows 11 x64; builds and tests run on headless Linux x86_64.
- One root Cargo workspace with the binary package `dws`. Its dependencies are serde, serde_json, sha2, rust_decimal (serde feature), rusqlite 0.32 (bundled SQLite), base64, flate2 (rust_backend only) and quick-xml. Cargo.lock is tracked.
- Folders: `src/` holds code, `tests/` holds integration tests, `.conveyor/` holds these rules.
- Modules: `src/main.rs` has the entry point, the `selection()` validator and its unit tests; `src/domain.rs` has `choose()`, `KeyState`, the versioned records with `combat_key()` and `price_key()`, and their unit tests; `src/storage.rs` has the versioned SQLite store (migration, transactional edits, undo, redo, export, cache clear, erase) and its tests; `src/imports.rs` has `parse_build()` and `parse_item()`, which read bounded PoB 2 exports and copied items, and their unit tests; `src/market.rs` has `prepare()`, which reads a manual listing paste, and `handoff()`, which classifies a listing link, and their unit tests; `src/pricing.rs` has `quote()`, `Wallet`, `Verdict`, the exchange `pair_rate()` and `exchange_rate()` over an injected `Transport`, and its tests; `src/simulation.rs` has the calculation worker `Host` and its scripted tests; `src/constraints.rs` has `validate()` over `PatchRules` and `Limits`, and its tests; `src/art.rs` has `resolve()`, the `Mapping` and `Artwork` types and its unit tests; `src/optimizer.rs` has `enumerate()` over a `Pool`, which batches whole loadouts through an injected evaluation and judges them with `validate()` and `quote()`, and its tests.
- Example to copy: `src/main.rs`, the `selection()` validator and its `#[cfg(test)]` tests.
- Run: `cargo run --locked`. Test: `cargo test --workspace --locked`. Lint: `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- Test and lint run on Linux without a display, GPU or package installs.
- UI is exercised in memory with injected input and OS responses; native verification is reserved for Windows.

## Before you write code
- Read the files the issue names, and one nearby file of the same kind. Copy its layout, names and error handling.
- Search for a function that already does the job before you write a new one.
- When the issue does not match the code, say so in your reply. Do not guess a name, a field or a response shape.

## Code
- Do only what the Done-when items ask. No extra options, no unused code, no unrelated changes.
- One job for each function. Give names that say what the thing is.
- Put calculations in plain functions with no network, file or screen access, so a test can call them.
- Do not hide a failure. Do not return an empty or default value when a read or a request fails: report the error.
- Add a dependency only when the issue names it.
- No keys, tokens, account names or home folder paths in any file. This repository is public.
- Do not add `println!` or demo output to `src/main.rs` unless the issue's `## Done when` or visible section asks for it; exercise modules from their tests instead.
- Before finishing, check that every helper, record kind and behavior named in `## Design` is wired and called outside tests.
- At parse and decode boundaries, reject blank required strings, unknown or unread fields and attributes across all sibling readers, and mismatched hashes. Keep version and invariant fields private.

## Tests
- Each behavior you add or fix has a test that fails without your change.
- Check exact values, and include one bad or empty input.
- Tests use saved sample data, never the live network.
- A card that adds or changes `src/<module>.rs` adds or updates its linked test file `tests/<module>.rs` (a Cargo test target Conveyor runs), besides unit tests in `src/`. Until `dws` has a library target, a file under `tests/` reaches only the binary (`env!("CARGO_BIN_EXE_dws")`), not `src/` items.
- Never weaken, skip or delete a test to make it pass.
