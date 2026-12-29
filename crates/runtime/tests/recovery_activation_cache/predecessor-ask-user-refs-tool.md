# Pre-typed-refs `ask_user` fixtures

`predecessor-ask-user-refs-tool.json` is the actual `ask_user` ToolSpec before it gained `refs` and `supersedes`, and `predecessor-ask-user-catalogs.json` holds, for every effective catalog that carries it, the ordered tool names and `effective_catalog_digest`. Both were read from real requests at `origin/main` `fea70cc0` with a temporary test: each role as a conversation root and as a delegated child (an Orchestrator is never a delegated child), and the Orchestrator as a lane root. The specs were dumped with `serde_json`; nothing was reconstructed from the successor schema.

The catalogs are those of the recovery-cache test process (`ask_user_catalogs.rs`), so they are only comparable with catalogs collected by that code.
