//! What `hitl.reviewer.model` means: one function for the CLI and the runtime.

use crate::model::{ModelRegistry, default_endpoint};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    /// The `models:` key, after role indirection.
    pub id: String,
    pub provider: String,
    pub model: String,
    /// `base_url`, else the provider's default; empty when it has none.
    pub endpoint: String,
}

/// A `models:` id, or a role, which resolves to its `primary` only. Unlike
/// `ModelRegistry::resolve_role`, a missing primary is an error: a fallback
/// would review with a model nobody evaluated.
pub fn resolve(registry: &ModelRegistry, model_id: &str) -> anyhow::Result<ResolvedModel> {
    let id = match registry.roles.get(model_id) {
        Some(role) if !registry.models.contains_key(model_id) => role.primary.as_str(),
        _ => model_id,
    };
    let e = registry
        .models
        .get(id)
        .ok_or_else(|| anyhow::anyhow!("model `{id}` is not in models.yaml"))?;
    Ok(ResolvedModel {
        id: id.to_string(),
        provider: e.provider.clone(),
        model: e.model.clone(),
        endpoint: e
            .base_url
            .clone()
            .or_else(|| default_endpoint(&e.provider).map(str::to_string))
            .unwrap_or_default(),
    })
}

/// Whether the model a provider says it used is the one asked for. Providers
/// answer an alias with its dated snapshot (`m` -> `m-20260101`) and Ollama
/// adds `:latest`; anything else is another model.
pub fn served_matches(requested: &str, served: &str) -> bool {
    let Some(rest) = served.strip_prefix(requested) else {
        return false;
    };
    const DATE_DIGITS: usize = 8;
    rest.is_empty()
        || rest == ":latest"
        || rest.strip_prefix('-').is_some_and(|d| {
            d.chars().all(|c| c.is_ascii_digit() || c == '-')
                && d.chars().filter(char::is_ascii_digit).count() == DATE_DIGITS
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const REG: &str = "schema_version: 1
models:
  a: {provider: openai, model: m-a, base_url: 'http://127.0.0.1:1/v1'}
  b: {provider: anthropic, model: m-b}
roles:
  reviewer: {primary: b}
  broken: {primary: gone, fallback: a}
";

    #[test]
    fn ids_roles_and_no_fallback() {
        let r: ModelRegistry = serde_yaml_ng::from_str(REG).unwrap();
        assert_eq!(resolve(&r, "a").unwrap().endpoint, "http://127.0.0.1:1/v1");
        let b = resolve(&r, "reviewer").unwrap();
        assert_eq!((b.id.as_str(), b.model.as_str()), ("b", "m-b"));
        assert_eq!(b.endpoint, default_endpoint("anthropic").unwrap());
        assert!(resolve(&r, "nope").is_err());
        assert!(resolve(&r, "broken").is_err(), "a fallback is never used");
    }

    #[test]
    fn served_model_must_be_the_requested_one() {
        for ok in ["m-1", "m-1-20260101", "m-1-2026-01-01", "m-1:latest"] {
            assert!(served_matches("m-1", ok), "{ok}");
        }
        for bad in ["m-2", "m-1-mini", "m-10", "m-1-5", "x/m-1", ""] {
            assert!(!served_matches("m-1", bad), "{bad}");
        }
    }
}
