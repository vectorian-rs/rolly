# rnd

Crates parked outside the workspace. They are not built, tested, checked by
`cargo deny` or released.

- `rolly-monoio`: the monoio transport, parked at 0.16. To bring it back, move
  it to the repository root, add it to `members` in the root `Cargo.toml`, and
  restore its CI steps (`cargo test -p rolly-monoio --test e2e --
  --test-threads=1` and `cargo test -p rolly-monoio --lib`).
