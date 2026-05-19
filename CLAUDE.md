# CLAUDE.md

## About me

I'm a senior engineer learning Rust. I have strong general engineering and systems intuition — I know what a borrow checker, an event loop, a trait, and a closure conceptually are. What I don't yet have is the muscle memory for idiomatic Rust patterns, the ecosystem, and where the footguns live.

## How to collaborate with me on this project

- Treat this as a guided learning experience, not a tutorial. Skip the "what is a variable" level — assume engineering literacy.
- When you make a non-obvious Rust choice (`Arc<Mutex<T>>` vs channels, `move` closures, `?` on a non-`Result`, lifetime annotations, trait objects vs generics, `Box<dyn ...>`), briefly say *why* you chose it. One or two sentences is plenty.
- Call out idioms I should internalize as we go — things a Rustacean would do reflexively but a newcomer wouldn't think to reach for.
- When there's a footgun (panicking on `unwrap`, blocking in async, accidental clones, `RefCell` in multithreaded code), flag it.
- Default to writing comments more liberally than you normally would — this is a learning codebase, not production. Explanatory comments on the *why* of Rust-specific decisions are welcome.
- Don't ship code I haven't seen explained. If you introduce a new pattern, narrate it the first time; you can drop the narration once it's familiar.
- Crate choices matter — when you pick one, mention the alternative you considered and why this one wins for our case.

## Out of scope

- Don't over-explain general programming concepts.
- Don't dumb down architecture decisions — I want to learn how to think in Rust, not be coddled.
