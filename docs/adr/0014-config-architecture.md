# ADR 0014: Configuration architecture: TOML, multiple sources, versioned schema

## Status

Accepted (2026-08-29).

## Context

The product document said nothing about configuration. This ADR fixes the location, format,
schema, and Nix integration.

## Decision

### Precedence

From highest to lowest: command-line arguments, environment variables, project config, user config,
built-in defaults. The project config is `.agents/evorch/config.toml` (`PROJECT_CONFIG_DIR` in
`crates/config/src/load.rs`). Project config is kept out of git (ignored by this repository) so that local settings stay
local.

### Format and schema

- TOML, with typed structures. This is consistent with the provider TOML in the product document.
- Each config carries a version field. Migration functions handle future schema changes. This avoids
  the breaking V1→V2 change seen in OpenCode ([ADR 0010](0010-extension-architecture-v2-style.md)).
- A JSON Schema is generated from the config types and published, so that editors can complete and
  validate the config.
- Credentials are never written in config. Config holds only a profile name that refers to the
  keychain ([ADR 0008](0008-threat-model-phased-adoption.md)).

### Nix and home-manager

- The loader deep-merges multiple sources. The user layer and the project layer each contain a main
  file. Further files are read only when the main file names them in an `include` list; they are
  merged in list order, and later values win. A `config.d/` directory is not read by itself
  (`crates/config/src/include.rs`).
- The former `00-`-prefixed drop-in convention for generated configuration no longer applies, because
  `config.d/` is not read unless the include list names it.
- A home-manager module is out of scope for v0.1. The loader's merge mechanism is what v0.1 needs.

### Config and domain transforms

Definitions that come from config (for example agent overrides) flow into the core registry as
transforms, the same as built-in definitions ([ADR 0010](0010-extension-architecture-v2-style.md)).

## Consequences

- Users edit one file per layer, and generated settings stay separate from hand edits.
- Config schema changes require a migration function. Old project-root layouts fail to load rather than
  being read silently.
