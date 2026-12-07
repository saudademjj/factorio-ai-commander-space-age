# Configure an LLM provider

Use `fai setup` to create `server/config.toml` if you have not already configured a server. Copy **one** of the `[agent]` examples into the existing table, or use its shell environment example before running `fai agent`. With a cloud provider, replace the example secret with a key for that provider. Do not commit keys to the repository. Set `model` or `FAI_LLM_MODEL` if you want to override the built-in default.

The shell snippets use POSIX syntax. In PowerShell, for example, use `$env:FAI_LLM_PROVIDER = "deepseek"` rather than `export FAI_LLM_PROVIDER=deepseek`. Supply provider keys in your own local environment even when the provider itself is configured in TOML.

## DeepSeek

```toml
[agent]
provider = "deepseek"
```

```sh
export FAI_LLM_PROVIDER=deepseek
export DEEPSEEK_API_KEY='YOUR_DEEPSEEK_KEY'
```

## OpenAI

```toml
[agent]
provider = "openai"
```

```sh
export FAI_LLM_PROVIDER=openai
export OPENAI_API_KEY='YOUR_OPENAI_KEY'
```

## Anthropic

```toml
[agent]
provider = "anthropic"
```

```sh
export FAI_LLM_PROVIDER=anthropic
export ANTHROPIC_API_KEY='YOUR_ANTHROPIC_KEY'
```

## Google Gemini

```toml
[agent]
provider = "gemini"
```

```sh
export FAI_LLM_PROVIDER=gemini
export GEMINI_API_KEY='YOUR_GEMINI_KEY'
```

`GOOGLE_API_KEY` also works if `GEMINI_API_KEY` is unset or empty.

## OpenRouter

Specify the official OpenRouter base URL in addition to `auto` so provider selection does not depend on what other provider keys are set.

```toml
[agent]
provider = "auto"
base_url = "https://openrouter.ai/api/v1"
```

```sh
export FAI_LLM_PROVIDER=auto
export FAI_LLM_BASE_URL=https://openrouter.ai/api/v1
export OPENROUTER_API_KEY='YOUR_OPENROUTER_KEY'
```

For this official address, the agent recognizes the provider and can read `OPENROUTER_API_KEY`. This is not a generic fallback for custom addresses.

## Local OpenAI-compatible server

For Ollama, replace the example model with one available on your server. For vLLM, replace the URL and model with your server's OpenAI-compatible endpoint and served model name. The address is relative to the machine running the agent. Use a value for `api_key` only if the server expects a bearer token.

```toml
[agent]
provider = "openai"
base_url = "http://localhost:11434/v1"
model = "qwen2.5:14b"
api_key = "" # Set this only if this local endpoint requires a key
```

```sh
export FAI_LLM_PROVIDER=openai
export FAI_LLM_BASE_URL=http://localhost:11434/v1
export FAI_LLM_MODEL=qwen2.5:14b
export FAI_LLM_API_KEY='' # Use only a key issued for this endpoint
```

### Keep the custom URL and key together

For a custom address that requires a key, configure both on the same layer:

| Layer | Set the pair together |
| --- | --- |
| `server/config.toml` | `base_url` and `api_key` in `[agent]` |
| Environment | `FAI_LLM_BASE_URL` and `FAI_LLM_API_KEY` |
| Command line | `--base-url` and `--api-key` |

When an override changes the URL, the agent drops a key from an earlier layer. For example, an environment key is not reused when `--base-url` supplies a different custom address without `--api-key`. The rule prevents a credential intended for one address from being sent to another. Prefer environment variables over placing a real key in a shell command or a tracked file.

The CLI also accepts `--provider` and `--model`. For a keyless local server you can run:

```sh
fai agent --provider openai --base-url http://localhost:11434/v1 --model qwen2.5:14b
```

## Optional guardrails

Add these fields to the same `[agent]` table, not to a second table:

| Field | Meaning |
| --- | --- |
| `max_tool_rounds` | Maximum rounds of tool use in a request; defaults to 12 (valid range 1 to 40). |
| `max_session_tokens` | Cumulative model input and output token budget for the process. Reaching the limit stops a later request; `0` means unlimited. |
| `max_daily_tokens` | Token budget per ledger and UTC day; `0` means unlimited. |
| `chat_only` | When true, respond to player `@ai` chat without proactively responding to power shortage or attack events. |
| `allowed_players` | List the player names allowed to call the agent. An empty list allows all players. |

These options limit the agent's behavior; they do not change the provider's billing or account limits. See [the sample configuration](../server/config.example.toml) for the remaining settings.
