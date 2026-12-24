# Providers

Add a provider in **Model Settings** (see [README](../README.md#2-register-a-provider)). Settings
are also written to the configuration file as `[providers.<name>]` with `type` set to the value
below ([configuration reference](config/evorch-core.md#providers-providerprofileconfig)).
Choosing which provider serves which role is described in the
[model routing guide](model-routing-guide.md).

| Provider | `type` | Authentication | Notes |
| --- | --- | --- | --- |
| Claude API | `anthropic` | API key | |
| Claude subscription | `anthropic-subscription` | Browser sign-in with your Claude account | Keep the Extra Usage setting of the account turned off. evorch cannot read it reliably, so check it on the account page. Linux x86_64, or macOS on Apple Silicon at a [weaker sandbox level](config/evorch-core.md#the-claude-subscription-on-macos); Nix build only |
| OpenAI API | `openai` | API key | Image generation is available only with this type ([image generation](image-generation.md)) |
| ChatGPT (Codex) | `openai-codex` | Sign in with ChatGPT (browser) | |
| Cursor | `cursor` | Browser sign-in, or a Cursor user API key | |
| Kimi subscription | `kimi-subscription` | Kimi Code API key | |
| OpenRouter | `openrouter` | API key | |
| OpenAI-compatible | `openai-compatible` | API key and base URL | |
| OpenCode Go | `opencode-go` | API key | |
| Neuralwatt | `neuralwatt` | API key | |
