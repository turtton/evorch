# ADR 0038: Image generation tool and image generation model kind

## Status

Accepted (2026-10-22). It extends the `render_artifact` of [ADR 0029](0029-conversation-artifacts.md): it accepts files under the
thread's scratch area, and it embeds images that an HTML file references by relative path.

## Context

Design discussions needed material such as illustrations, icons, backgrounds, and textures, which an HTML mockup cannot supply by itself.
Generated images could be used directly or kept only as reference, at the agent's discretion.

Findings at the time:

- Codex can generate and edit images under a ChatGPT subscription other than the free plan. Images count against the usual Codex quota and
  use it faster than text turns.
- Codex itself calls a dedicated image endpoint, not the hosted image tool of the Responses API. The request is JSON with a prompt, a model,
  and optional size, quality, background, and count. An edit adds reference images as data URLs. The reply is a non-streamed JSON with base64 data
  and usage. Codex fixes the model and always sends automatic size and quality. Some third-party reports say that a sent model name is ignored.
- The public OpenAI API has the same two endpoints. Image model names change over time, and some are retired.
- evorch already has the Codex OAuth session and headers, optional provider capabilities, role chains for roles that are not run as agents
  ([ADR 0030](0030-role-model-chains.md)), tool results that can carry images, and the artifact tools.
- A profile registered with an OpenAI API key lists all models without filtering, so an image model can enter a normal role chain.

## Decision

### The image model is named in a role chain

- Add a role `image_generator`. Like the compactor, it is a binding that is not run as an agent, with a chain of routes. The role profile has the same field.
- If `models` is empty, image generation is disabled. There is no implicit fallback to a route with the role's name.
- Resolution, fallback, and cooldown use the machinery of [ADR 0030](0030-role-model-chains.md). For example, generation can use a Codex subscription and move to an
  OpenAI API key when the subscription quota runs out.

### Models carry a kind tag

- A provider profile's model entry gains a kind: `chat` or `image_generation`.
- When omitted, the kind is inferred from the model name by a fixed list of prefixes. An explicit tag takes precedence over inference.
- When the GUI adds a model (from a fetched list or typed by hand), it writes the inferred kind as an explicit tag. For Codex profiles, which do not list image models, the GUI
  offers the known image model as an extra candidate.
- A route candidate without a model uses the profile's default model, which must be a `chat` model.

### Kinds are checked in both directions

- Normal role and category chains must contain only `chat` candidates.
- The `image_generator` chain must contain only `image_generation` candidates, and only profiles of providers that support image generation (Codex and OpenAI).
- A route must not mix kinds. The automatic grouping of [ADR 0030](0030-role-model-chains.md) also keys on kind.
- Strict loading reports an error, and normal loading reports a warning. The role fails when it is used, as with an undefined route. The resolved model's kind is checked at run time too.
- The GUI offers only models of the right kind for each role.

### Provider capability

- `ProviderClient` gains an optional `image_generation` capability with two operations, generate and edit. Requests and replies have the same shape for Codex and the public API.
- Codex calls its image endpoints with the ChatGPT session and the existing headers. The public OpenAI provider calls its own endpoints with an API key.
- Other providers, including `openai-compatible`, do not support it.
- Usage is recorded in the existing usage events.

### The `generate_image` tool

- Grants follow `render_artifact`: visual-category workers and the root worker of a conversation. When the conversation root is the Orchestrator, it delegates to a visual worker to use the tool. The tool is granted only when the run has an `image_generator` chain.
- Arguments: the prompt, the destination, up to five reference images for editing, a transparent-background option, a thumbnail option, and optional size and quality. The description notes that Codex may ignore size and quality.
- Destinations and reference images must lie inside the project workspace or the thread's scratch area. Writes pass the same boundary and ownership checks as `write`.
- A thumbnail (long edge limited, JPEG or PNG) may be saved alongside, sized for embedding in an HTML mockup.
- The result returns the saved path and a preview. The agent decides whether to use, keep as reference, or regenerate.
- Reference images are sent to a different destination than the conversation model (OpenAI). The tool description and the result say so. No consent screen is added.

### Changes to `render_artifact` (ADR 0029)

- It accepts files in the thread's scratch area as well as the workspace, which matches the wording "workspace or scratch" of ADR 0029.
- When an HTML file is imported, relative image references (`<img src>` and CSS `url()`) that point inside the workspace or scratch are replaced by data URIs. A reference outside the boundary, a missing reference, or a reference in an unsupported form causes the import to be rejected, with the reference named. `http(s):` and `data:` references are left unchanged.
- The original HTML limit stays at 2 MiB, and a separate limit applies after embedding.

## Consequences

- In design discussions, generated material can be built into HTML mockups. Editing with reference images keeps a series in one style.
- Image generation uses the Codex quota quickly. Usage display shows how much was used, but no per-tool limit is set in this decision.
- The Codex endpoint is not a published specification. If it changes, the Codex route stops working, and the OpenAI API key route serves as the fallback in the chain.
- The model entry gains a kind. The inference from name means existing configuration needs no migration.

## Open questions

- Whether using the image endpoint with a ChatGPT login from clients other than Codex is permitted by the terms of use is not confirmed.
- Whether `model`, `size`, and `quality` actually take effect on the Codex route is not confirmed.
- Support for `openai-compatible` providers that have an image endpoint is deferred.
- Evaluation of generated results by a model other than the conversation model (for example delegation to the multimodal looker) is to be considered when needed.
