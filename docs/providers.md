# Providers

Add a provider in **Settings** › **Providers** › **Add**, then sign in or enter its key,
select the models to enable, choose a default, and save. Settings are also written to the
configuration file as `[providers.<name>]` with `type` set to the value below
([configuration reference](config/evorch-core.md#providers-providerprofileconfig)).

| Provider | `type` | Authentication | How to register |
| --- | --- | --- | --- |
| Claude API | `anthropic` | API key | Add, then enter the key (or read it from an environment variable) |
| Claude subscription | `anthropic-subscription` | Browser sign-in with your Claude account | Add, then **Sign in** and paste the code shown on the page |
| OpenAI API | `openai` | API key | Add, then enter the key. Image generation is available only with this type ([image generation](image-generation.md)) |
| ChatGPT (Codex) | `openai-codex` | Sign in with ChatGPT (browser) | Add, then **Sign in** |
| Cursor | `cursor` | Browser sign-in, or a Cursor user API key | Add, then **Sign in** or **Authenticate with API key** |
| Kimi subscription | `kimi-subscription` | Kimi Code API key | Add, then enter the key |
| OpenRouter | `openrouter` | API key | Add, then enter the key |
| OpenAI-compatible | `openai-compatible` | API key and base URL | Add, then enter the base URL and the key |
| OpenCode Go | `opencode-go` | API key | Add, then enter the key |
| Neuralwatt | `neuralwatt` | API key | Add, then enter the key |
| GitHub Copilot | `github-copilot` | Not yet documented | Not yet documented |

Keep the Extra Usage setting of each Claude subscription account turned off. evorch cannot read
that setting reliably, so check it on the account page.

Choosing which provider serves which role is described in the
[model routing guide](model-routing-guide.md).
