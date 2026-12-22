# Configure an LLM provider

Use `fai setup` to create `server/config.toml` if you have not already configured a server. Choose **one** provider example. If `server/config.toml` has no `[agent]` table, add the whole block. If it already has one, copy only the fields into that table; do not add a second `[agent]` header. Alternatively, use the shell example before running `fai agent`. With a cloud provider, replace the example secret with a key for that provider. Do not commit keys to the repository. Set `model` or `FAI_LLM_MODEL` if you want to override the built-in default.

When you switch providers, first remove any old `base_url`, `api_key`, and `model` from `[agent]`, and unset any `FAI_LLM_*` variables set for the old provider. A configured `api_key` takes priority over provider variables such as `DEEPSEEK_API_KEY`, so an old key can be sent to the new provider.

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

The default model is `gpt-6-luna`. The agent runs it with reasoning turned off (`reasoning_effort` is `none`), because the Chat Completions API only lets this model call tools that way.

## Anthropic

```toml
[agent]
provider = "anthropic"
```

```sh
export FAI_LLM_PROVIDER=anthropic
export ANTHROPIC_API_KEY='YOUR_ANTHROPIC_KEY'
```

The default model is `claude-sonnet-5-6`. `temperature` is not sent to Anthropic, because current Claude models reject it. The model's thinking counts toward `max_tokens` (default 8192) and takes time, so raise `max_tokens` if replies are cut off and `timeout_s` (default 90) if requests time out.

## Google Gemini

```toml
[agent]
provider = "gemini"
```

```sh
export FAI_LLM_PROVIDER=gemini
export GEMINI_API_KEY='YOUR_GEMINI_KEY'
```

The default model is `gemini-3.8-flash`. `GOOGLE_API_KEY` also works if `GEMINI_API_KEY` is unset or empty.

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

The default model is `anthropic/claude-sonnet-5.6`. For this official address, the agent recognizes the provider and can read `OPENROUTER_API_KEY`. This is not a generic fallback for custom addresses.

## Local OpenAI-compatible server

For Ollama, replace the example model with one available on your server. For vLLM, replace the URL and model with your server's OpenAI-compatible endpoint and served model name. The address is relative to the machine running the agent. For a keyless server, remove any `api_key` entry from `[agent]` in `server/config.toml`, or set `FAI_LLM_API_KEY` to an empty value, which clears that entry. Leave the variable unset, not empty, when you want the key from `config.toml`. If the endpoint requires a bearer token, use only a key issued for that endpoint.

```toml
[agent]
provider = "openai"
base_url = "http://localhost:11434/v1"
model = "qwen2.5:14b"
```

```sh
export FAI_LLM_PROVIDER=openai
export FAI_LLM_BASE_URL=http://localhost:11434/v1
export FAI_LLM_MODEL=qwen2.5:14b
```

### Keep the custom URL and key together

For a custom address that requires a key, configure both on the same layer:

| Layer | Set the pair together |
| --- | --- |
| `server/config.toml` | `base_url` and `api_key` in `[agent]` |
| Environment | `FAI_LLM_BASE_URL` and `FAI_LLM_API_KEY` |
| Command line | `--base-url` and `--api-key` |

When an override changes the URL, the agent drops a key from an earlier layer. For example, an environment key is not reused when `--base-url` supplies a different custom address without `--api-key`. The rule prevents a credential intended for one address from being sent to another. Prefer environment variables over placing a real key in a shell command or a tracked file. Remote endpoints that require a key need an `https://` URL: the agent refuses to send a key over `http://` to any address other than `localhost`, `127.0.0.0/8` or `::1`, including addresses on your own network.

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
| `chat_only` | When true, keep responding to player `@ai` chat and suppress non-task proactive events (for example, power shortages, attacks, or idle research). Events whose kind begins with `task_` are not filtered out by this setting. |
| `allowed_players` | List the player names allowed to call the agent. An empty list allows all players. |

These options limit the agent's behavior; they do not change the provider's billing or account limits. See [the sample configuration](../server/config.example.toml) for the remaining settings.
