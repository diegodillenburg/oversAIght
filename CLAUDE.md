# CLAUDE.md

Project-wide guidance for Claude Code sessions working in this repo.

## House style

- This codebase uses **inline narration heavily**. Non-obvious Rust choices (`Arc<Mutex<T>>` vs channels, `move` closures, `?` on a non-`Result`, lifetime annotations, trait objects vs generics, `Box<dyn …>`) carry a short comment explaining *why* — preserve that style when adding new patterns.
- When picking a crate, mention the alternative considered and why this one wins for the use case.
- Flag footguns (panicking on `unwrap`, blocking in async, accidental clones, `RefCell` in multithreaded code) at the call site.
- Default to commenting more liberally than you would in production code — this is intentional. The narration is the documentation.

## Out of scope

- Don't re-explain general programming concepts.
- Don't dumb down architecture decisions.
