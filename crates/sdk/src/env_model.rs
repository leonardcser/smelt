use protocol::ModelTarget;
use std::fmt;

/// The Anthropic model [`model_from_env`] picks when none is named.
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-5-5";

/// Why [`model_from_env`] found no model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvModelError {
    /// No provider is configured.
    NoProvider,
    /// The OpenAI-compatible server needs a model name.
    NoModel,
}

impl fmt::Display for EnvModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoProvider => "set OPENAI_API_KEY or OPENAI_BASE_URL, or ANTHROPIC_API_KEY",
            Self::NoModel => {
                "name the model the OpenAI-compatible server runs, as with SMELT_MODEL"
            }
        })
    }
}

impl std::error::Error for EnvModelError {}

/// The model the environment points at.
///
/// `OPENAI_API_KEY` or `OPENAI_BASE_URL` picks an OpenAI-compatible server,
/// at `https://api.openai.com/v1` unless `OPENAI_BASE_URL` says otherwise.
/// Otherwise `ANTHROPIC_API_KEY` picks Anthropic, and `ANTHROPIC_BASE_URL`
/// points its requests at a proxy. `model` names the model, or else
/// `SMELT_MODEL` does; Anthropic falls back to [`DEFAULT_ANTHROPIC_MODEL`].
pub fn model_from_env(model: Option<String>) -> Result<ModelTarget, EnvModelError> {
    model_from(|name| std::env::var(name).ok(), model)
}

fn model_from(
    var: impl Fn(&str) -> Option<String>,
    model: Option<String>,
) -> Result<ModelTarget, EnvModelError> {
    let var = |name: &str| var(name).filter(|value| !value.is_empty());
    let model = model.or_else(|| var("SMELT_MODEL"));
    let (openai_base, openai_key) = (var("OPENAI_BASE_URL"), var("OPENAI_API_KEY"));
    if openai_base.is_some() || openai_key.is_some() {
        return Ok(ModelTarget::new(
            "openai-compatible",
            openai_base.unwrap_or_else(|| "https://api.openai.com/v1".into()),
            openai_key.unwrap_or_default(),
            model.ok_or(EnvModelError::NoModel)?,
        ));
    }
    let key = var("ANTHROPIC_API_KEY").ok_or(EnvModelError::NoProvider)?;
    Ok(ModelTarget::new(
        "anthropic",
        var("ANTHROPIC_BASE_URL").unwrap_or_else(|| "https://api.anthropic.com/v1".into()),
        key,
        model.unwrap_or_else(|| DEFAULT_ANTHROPIC_MODEL.into()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(vars: &[(&str, &str)], model: Option<&str>) -> Result<ModelTarget, EnvModelError> {
        model_from(
            |name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            },
            model.map(Into::into),
        )
    }

    #[test]
    fn an_openai_compatible_server_comes_before_anthropic() {
        let vars = [
            ("OPENAI_BASE_URL", "http://localhost:11434/v1"),
            ("ANTHROPIC_API_KEY", "sk-ant"),
            ("SMELT_MODEL", "qwen3"),
        ];
        let target = pick(&vars, None).unwrap();
        assert_eq!(target.provider_type, "openai-compatible");
        assert_eq!(target.api_base, "http://localhost:11434/v1");
        assert_eq!(target.api_key, "");
        assert_eq!(target.model, "qwen3");

        let named = pick(&vars, Some("llama4")).unwrap();
        assert_eq!(named.model, "llama4");
    }

    #[test]
    fn an_openai_compatible_server_needs_a_model() {
        let vars = [("OPENAI_API_KEY", "sk"), ("SMELT_MODEL", "")];
        assert_eq!(pick(&vars, None).unwrap_err(), EnvModelError::NoModel);
    }

    #[test]
    fn anthropic_defaults_its_endpoint_and_model() {
        let target = pick(&[("ANTHROPIC_API_KEY", "sk-ant")], None).unwrap();
        assert_eq!(target.provider_type, "anthropic");
        assert_eq!(target.api_base, "https://api.anthropic.com/v1");
        assert_eq!(target.api_key, "sk-ant");
        assert_eq!(target.model, DEFAULT_ANTHROPIC_MODEL);
    }

    #[test]
    fn no_credentials_name_no_provider() {
        assert_eq!(pick(&[], Some("m")).unwrap_err(), EnvModelError::NoProvider);
    }
}
