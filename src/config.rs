use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::HashMap;
use std::env;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub endpoint: String,
    pub api_key: String,
    pub model: String,
    pub temperature: f32,
    pub max_completion_tokens: Option<u32>,
    /// 该模型是否支持图片输入,由配置中的 `attachment` 或 `modalities.input` 决定。
    pub supports_images: bool,
}

#[derive(Debug, Deserialize)]
struct GrokConfig {
    models: Option<ModelsConfig>,
    model: Option<HashMap<String, ModelConfig>>,
}

#[derive(Debug, Deserialize)]
struct ModelsConfig {
    default: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ModelConfig {
    model: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    env_key: Option<EnvKey>,
    api_backend: Option<String>,
    temperature: Option<f32>,
    max_completion_tokens: Option<u32>,
    /// 模型是否接受图片附件,例如 grok-4.5 配置中的 `attachment = true`。
    attachment: Option<bool>,
    /// 模型的输入/输出模态,例如 `modalities.input = ["text", "image"]`。
    modalities: Option<Modalities>,
}

#[derive(Debug, Deserialize)]
struct Modalities {
    #[serde(default)]
    input: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum EnvKey {
    One(String),
    Many(Vec<String>),
}

impl EnvKey {
    fn names(&self) -> Box<dyn Iterator<Item = &str> + '_> {
        match self {
            Self::One(name) => Box::new(std::iter::once(name.as_str())),
            Self::Many(names) => Box::new(names.iter().map(String::as_str)),
        }
    }
}

pub fn load_grok_config(path: &Path, model_override: Option<&str>) -> Result<ProviderConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read Grok config: {}", path.display()))?;
    let config: GrokConfig = toml::from_str(&text)
        .with_context(|| format!("invalid Grok config: {}", path.display()))?;
    let model_name = model_override
        .map(str::to_owned)
        .or_else(|| config.models.as_ref()?.default.clone())
        .context("Grok config has no default model and no model override was provided")?;
    let model_config = config
        .model
        .as_ref()
        .and_then(|models| models.get(&model_name))
        .with_context(|| format!("model {model_name} is not defined in Grok config"))?;

    if let Some(backend) = &model_config.api_backend
        && backend != "chat_completions"
    {
        bail!(
            "ApexCode currently supports chat_completions only; model {model_name} uses {backend}"
        );
    }
    let api_key = model_config
        .api_key
        .as_deref()
        .filter(|key| !key.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            model_config.env_key.as_ref().and_then(|names| {
                names
                    .names()
                    .find_map(|name| env::var(name).ok().filter(|value| !value.trim().is_empty()))
            })
        })
        .context("selected Grok model has no usable api_key or env_key")?;
    let endpoint = model_config
        .base_url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
        .map(chat_completions_endpoint)
        .context("selected Grok model has no base_url")?;
    let model = model_config
        .model
        .clone()
        .unwrap_or_else(|| model_name.clone());

    let supports_images = model_config.attachment == Some(true)
        || model_config
            .modalities
            .as_ref()
            .is_some_and(|modalities| modalities.input.iter().any(|item| item == "image"));

    Ok(ProviderConfig {
        endpoint,
        api_key,
        model,
        temperature: model_config.temperature.unwrap_or(0.1),
        max_completion_tokens: model_config.max_completion_tokens,
        supports_images,
    })
}

pub fn chat_completions_endpoint(base_url: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    if base_url.ends_with("/chat/completions") {
        base_url.to_string()
    } else if base_url.ends_with("/v1") {
        format!("{base_url}/chat/completions")
    } else {
        format!("{base_url}/v1/chat/completions")
    }
}

pub fn default_grok_config_path() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|home| home.join(".grok").join("config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn normalizes_provider_base_urls() {
        assert_eq!(
            chat_completions_endpoint("https://api.deepseek.com"),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_endpoint("https://api.example.com/v1/"),
            "https://api.example.com/v1/chat/completions"
        );
    }

    #[test]
    fn loads_model_from_grok_config_without_printing_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
[models]
default = "deepseek"

[model.deepseek]
model = "deepseek-v4-flash"
base_url = "https://api.deepseek.com"
api_key = "secret-test-key"
api_backend = "chat_completions"
"#,
        )
        .unwrap();

        let config = load_grok_config(&path, None).unwrap();
        assert_eq!(config.model, "deepseek-v4-flash");
        assert_eq!(
            config.endpoint,
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(config.api_key, "secret-test-key");
        assert_eq!(config.temperature, 0.1);
        assert_eq!(config.max_completion_tokens, None);
        assert!(!config.supports_images);
    }

    #[test]
    fn detects_image_support_from_attachment_and_modalities() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
[models]
default = "grok-4.5"

[model."grok-4.5"]
model = "grok-4.5"
base_url = "https://api.x.ai"
api_key = "secret-test-key"
api_backend = "chat_completions"
attachment = true

[model."grok-4.5".modalities]
input = ["text", "image"]
output = ["text"]
"#,
        )
        .unwrap();

        let config = load_grok_config(&path, None).unwrap();
        assert!(config.supports_images);
    }

    #[test]
    fn image_support_is_off_when_not_declared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
[models]
default = "text-only"

[model.text-only]
model = "text-only"
base_url = "https://api.example.com"
api_key = "secret-test-key"
api_backend = "chat_completions"

[model.text-only.modalities]
input = ["text"]
output = ["text"]
"#,
        )
        .unwrap();

        let config = load_grok_config(&path, None).unwrap();
        assert!(!config.supports_images);
    }
}
