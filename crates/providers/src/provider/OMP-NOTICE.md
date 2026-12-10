# oh-my-pi (OMP) notice for the providers crate

Parts of the Cursor and Claude providers are adapted from, or follow the
behavior of, [oh-my-pi](https://github.com/can1357/oh-my-pi) (MIT license). The
license text, with its copyright holders, is in
[`cursor/OMP-LICENSE`](cursor/OMP-LICENSE) and applies to all of the following.

| Scope | Files | Reference revision |
|---|---|---|
| Cursor provider (protocol, wire format, OAuth, models, quota, error classification) | `cursor/*.rs` and `cursor/*/` (the whole `cursor` module) | `1263bcd83293946b445e0561fc49a464366f0ead` |
| Claude provider: request identity (device/session metadata derivation, JSON field order) | `claude/identity.rs` | `470b7efb67673960d37e3e64584669e6e9caad1c` (see `docs/dev/claude-compatibility.md`) |
| Claude provider: usage/quota normalization (precedence and fallback rules) | `claude/quota.rs` | same |
| Claude provider: OAuth direct Messages transport strategy and custom-tool-name prefix | `claude/` (the strategy is documented in `docs/dev/claude-compatibility.md`; the code is evorch's own implementation) | same |

Everything else in the crate is licensed as described in the repository root
(`LICENSE-MIT` / `LICENSE-APACHE`). The full third-party list is in
`THIRD_PARTY_NOTICES.md`.
