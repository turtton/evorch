# Builtin skills

Builtin skills are compiled into the runtime binary. They are the lowest-priority
fallback: repo `.agents/evorch/skills` → repo `.agents/skills` → user config
`evorch/skills` → `$HOME/.agents/skills` → builtin.
User config honors `$XDG_CONFIG_HOME` (falling back to `$HOME/.config`).
The shared user agents directory requires a non-empty `$HOME`; XDG alone does
not resolve it. Missing skill directories are allowed.
A filesystem skill with the same name overrides its builtin counterpart.

## Available skills

- `git-best-practices`: consult before Git work or delegation. Prefer the target
  repository's commit-message and branch-naming rules over generic conventions;
  protect existing work, review staged changes, and verify the published commit.
  The skill content is repository- and agent-runtime-independent; integration
  instructions below are documentation for this runtime, not part of the skill.

Discovery exposes only the name and description. A model can request the body
with `skill_load({"name":"git-best-practices"})`; an Orchestrator can provide it
to a Worker with `delegate(..., load_skills=["git-best-practices"])`.
This is guidance, not a commit hook, mandatory automatic loading, or permission
to execute Git operations.

`evorch-setup` is a product support skill for all evorch users, not a guide
for developing this repository. Normal discovery and explicit loading follow
the same filesystem precedence. The official Settings assistant starts in a
reserved workspace and uses the embedded body on its first turn, independent
of a same-name filesystem skill. Loading the skill is not an authorization to
prepare or approve changes.

## evorch development guide

The repository-local skill
[evorch-builtin-skill-authoring](../../../../.agents/evorch/skills/evorch-builtin-skill-authoring/SKILL.md)
documents the implementation and validation steps in detail. It is discovered
only from this project's `.agents/evorch/skills` and is not registered as a builtin.

## Adding a skill

1. Add `<name>/SKILL.md` with valid Agent Skills frontmatter. The `name` must match
   the directory. Keep the description explicit about when to consult the skill.
2. Register it in `src/skill/builtin.rs` using `include_str!`. Metadata and the body
   are derived from this single source; do not duplicate the description in Rust.
3. Register any bundled UTF-8 resources using safe relative keys (`file` or
   `dir/file`) and `include_str!` in the resource table.
4. Add tests for discovery, body loading, filesystem overrides, and relevant
   runtime/cache contracts. Rebuild to include the new content.

Filesystem additions are re-discovered at run boundaries. Builtin changes require
an updated binary; they are not loaded from the source tree at runtime.
