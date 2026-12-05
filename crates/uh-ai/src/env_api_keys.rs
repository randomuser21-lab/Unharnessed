//! Environment variable API key resolution.
//! Ported from `packages/ai/src/env-api-keys.ts`.

/// Environment variable names that can provide an API key for a provider.
/// Only OpenAI-compatible providers are served by this fork.
#[must_use]
pub fn get_api_key_env_vars(provider: &str) -> Option<Vec<&'static str>> {
    let env_var = match provider {
        "openai" => "OPENAI_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        "deepseek" => "DEEPSEEK_API_KEY",
        "groq" => "GROQ_API_KEY",
        "cerebras" => "CEREBRAS_API_KEY",
        "xai" => "XAI_API_KEY",
        "vercel-ai-gateway" => "AI_GATEWAY_API_KEY",
        "zai" => "ZAI_API_KEY",
        "minimax" => "MINIMAX_API_KEY",
        "minimax-cn" => "MINIMAX_CN_API_KEY",
        "moonshotai" | "moonshotai-cn" => "MOONSHOT_API_KEY",
        "huggingface" => "HF_TOKEN",
        "fireworks" => "FIREWORKS_API_KEY",
        "opencode" | "opencode-go" => "OPENCODE_API_KEY",
        "kimi-coding" => "KIMI_API_KEY",
        "cloudflare-workers-ai" | "cloudflare-ai-gateway" => "CLOUDFLARE_API_KEY",
        "xiaomi" => "XIAOMI_API_KEY",
        "xiaomi-token-plan-cn" => "XIAOMI_TOKEN_PLAN_CN_API_KEY",
        "xiaomi-token-plan-ams" => "XIAOMI_TOKEN_PLAN_AMS_API_KEY",
        "xiaomi-token-plan-sgp" => "XIAOMI_TOKEN_PLAN_SGP_API_KEY",
        _ => return None,
    };
    Some(vec![env_var])
}

/// Find configured environment variables that can provide an API key for a
/// provider.
pub fn find_env_keys(provider: &str) -> Option<Vec<String>> {
    let env_vars = get_api_key_env_vars(provider)?;
    let found: Vec<String> = env_vars
        .into_iter()
        .filter(|env_var| std::env::var_os(env_var).is_some_and(|v| !v.is_empty()))
        .map(std::string::ToString::to_string)
        .collect();
    if found.is_empty() {
        None
    } else {
        Some(found)
    }
}

/// Get an API key for a provider from known environment variables.
#[must_use]
pub fn get_env_api_key(provider: &str) -> Option<String> {
    let env_var = get_api_key_env_vars(provider)?.into_iter().next()?;
    let value = std::env::var(env_var).ok()?;
    (!value.is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_provider_env_vars() {
        assert_eq!(
            get_api_key_env_vars("openai").unwrap(),
            vec!["OPENAI_API_KEY"]
        );
        assert_eq!(
            get_api_key_env_vars("deepseek").unwrap(),
            vec!["DEEPSEEK_API_KEY"]
        );
        assert!(get_api_key_env_vars("unknown-provider").is_none());
    }
}
