//! Bind an explicit model to its own credential once at startup. The host
//! supplies model, credential and endpoint settings.

use std::{fmt, str::FromStr};

use crate::{Provider, ProviderProfile};

/// Invalid configuration. Errors deliberately omit untrusted values.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("expected a provider/model reference with a nonempty model id")]
    InvalidModel,
    #[error("unknown or disabled provider, select an enabled provider")]
    UnsupportedProvider,
    #[error("supply a nonempty provider API key")]
    MissingKey,
    #[error("remove embedded control characters from the provider API key")]
    InvalidKey,
    #[error("use an HTTP(S) provider URL with a host and without credentials")]
    InvalidEndpoint,
    #[error("context window and image cost must be positive when supplied")]
    InvalidLimit,
    #[error("Daybreak Blue needs a direct OpenAI Responses model, not another backend")]
    UnsupportedAccessProgram,
}

#[derive(Clone, PartialEq, Eq)]
enum Backend {
    #[cfg(feature = "anthropic")]
    Anthropic { base_url: Option<String> },
    #[cfg(feature = "openai")]
    Responses {
        base_url: Option<String>,
        daybreak_blue: bool,
    },
    #[cfg(feature = "gemini")]
    Interactions { base_url: Option<String> },
    #[cfg(feature = "openai")]
    Gateway {
        base_url: String,
        context_token_limit: Option<u64>,
        image_tokens: Option<u64>,
    },
}

impl Backend {
    fn direct(name: &str) -> Result<Self, ModelError> {
        match name {
            #[cfg(feature = "anthropic")]
            "anthropic" => Ok(Self::Anthropic { base_url: None }),
            #[cfg(feature = "openai")]
            "openai" => Ok(Self::Responses {
                base_url: None,
                daybreak_blue: false,
            }),
            #[cfg(feature = "gemini")]
            "gemini" => Ok(Self::Interactions { base_url: None }),
            _ => Err(ModelError::UnsupportedProvider),
        }
    }
}

/// An operator-selected provider and model, before credential resolution.
#[derive(Clone, PartialEq, Eq)]
pub struct ModelRef {
    backend: Backend,
    model: String,
}

impl fmt::Debug for ModelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelRef")
            .field("provider", &self.provider_name())
            .field("model", &self.model)
            .finish()
    }
}

impl FromStr for ModelRef {
    type Err = ModelError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (name, model) = value.split_once('/').ok_or(ModelError::InvalidModel)?;
        if model.is_empty()
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
        {
            return Err(ModelError::InvalidModel);
        }
        Ok(Self {
            backend: Backend::direct(name)?,
            model: model.to_owned(),
        })
    }
}

impl ModelRef {
    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn provider_name(&self) -> &'static str {
        match self.backend {
            #[cfg(feature = "anthropic")]
            Backend::Anthropic { .. } => "anthropic",
            #[cfg(feature = "openai")]
            Backend::Responses { .. } => "openai",
            #[cfg(feature = "gemini")]
            Backend::Interactions { .. } => "gemini",
            #[cfg(feature = "openai")]
            Backend::Gateway { .. } => "openai_gateway",
        }
    }

    /// The name a host can look up in its own credential store.
    pub fn credential_key(&self) -> &'static str {
        match self.backend {
            #[cfg(feature = "anthropic")]
            Backend::Anthropic { .. } => "ANTHROPIC_API_KEY",
            #[cfg(feature = "openai")]
            Backend::Responses { .. } => "OPENAI_API_KEY",
            #[cfg(feature = "gemini")]
            Backend::Interactions { .. } => "GEMINI_API_KEY",
            #[cfg(feature = "openai")]
            Backend::Gateway { .. } => "LLM_GATEWAY_API_KEY",
        }
    }

    pub fn bind(&self, key: &str) -> Result<ResolvedModel, ModelError> {
        let key = key.trim();
        if key.is_empty() {
            return Err(ModelError::MissingKey);
        }
        if key.chars().any(char::is_control) {
            return Err(ModelError::InvalidKey);
        }
        if self.model.trim().is_empty() {
            return Err(ModelError::InvalidModel);
        }
        Ok(ResolvedModel {
            key: key.to_owned(),
            reference: self.clone(),
            anthropic_policy: AnthropicPolicy::Standard,
        })
    }
}

fn validate_endpoint(value: &str) -> Result<(), ModelError> {
    // The URL parser repairs malformed HTTP URLs such as "https:///path"
    // by moving a path segment into the host. Require an explicit authority
    // before allowing the client to send credentials there.
    let url = url::Url::parse(value).map_err(|_| ModelError::InvalidEndpoint)?;
    let authority = value
        .split_once("://")
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case(url.scheme()))
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
        .ok_or(ModelError::InvalidEndpoint)?;
    if authority.is_empty()
        || authority.contains('@')
        || value.contains(['\\', '\n', '\r', '\t'])
        || !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(ModelError::InvalidEndpoint);
    }
    Ok(())
}

/// Validated model selection and credentials. Create a new agent or side-call
/// client from this binding without re-reading the host's configuration.
///
/// With a finite token budget, OpenAI Responses and Gemini Interactions
/// limit each reply to the remaining allowance or the per-request ceiling,
/// whichever is smaller. The ceilings are 16,384 and 65,536 tokens respectively.
/// Setting `max_tokens` to zero removes the run's token limit and omits the
/// output cap on these requests.
///
/// Pass the host's `provider/model` selection and credential store at startup.
///
/// ```no_run
/// use simulacra_provider::{ModelError, ModelRef, Provider, ResourceBudget};
/// use std::collections::HashMap;
///
/// type Client = (Box<dyn Provider>, ResourceBudget);
///
/// fn clients(route: &str, keys: &HashMap<String, String>) -> Result<(Client, Client), ModelError> {
///     let selected: ModelRef = route.parse()?;
///     let key = keys.get(selected.credential_key()).ok_or(ModelError::MissingKey)?;
///     let model = selected.bind(key)?;
///     let run = ResourceBudget::new(4_000_000, 40, Default::default(), 0);
///     let side = ResourceBudget::new(model.side_call_limit(256), 1, Default::default(), 0);
///     Ok(((model.agent(), run), (model.side_call(), side)))
/// }
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    reference: ModelRef,
    key: String,
    anthropic_policy: AnthropicPolicy,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnthropicPolicy {
    Standard,
    LegacyContext,
    LegacyAgent,
}

impl fmt::Debug for ResolvedModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedModel")
            .field("provider", &self.provider_name())
            .finish_non_exhaustive()
    }
}

impl ResolvedModel {
    /// Legacy model ids can contain a vendor prefix or a window suffix.
    pub fn anthropic(model: &str, key: &str) -> Result<Self, ModelError> {
        ModelRef {
            backend: Backend::direct("anthropic")?,
            model: model.to_owned(),
        }
        .bind(key)
    }

    /// Like [`Self::anthropic`], preserving the old runtime's compaction target.
    /// Match the raw ID, including any vendor prefix. An unrecognized ID
    /// leaves the target unset for the runtime's 128,000-token fallback.
    pub fn anthropic_with_legacy_context(model: &str, key: &str) -> Result<Self, ModelError> {
        Ok(Self {
            anthropic_policy: AnthropicPolicy::LegacyContext,
            ..Self::anthropic(model, key)?
        })
    }

    /// Preserve the compaction target of [`Self::anthropic_with_legacy_context`]
    /// and match raw model substrings for agent output limits and history edits.
    /// Use this when migrating a host that used those rules for its aliases.
    pub fn anthropic_with_legacy_policy(model: &str, key: &str) -> Result<Self, ModelError> {
        Ok(Self {
            anthropic_policy: AnthropicPolicy::LegacyAgent,
            ..Self::anthropic(model, key)?
        })
    }

    /// Bind a Chat Completions gateway with host-supplied context estimates.
    #[cfg(feature = "openai")]
    pub fn gateway(
        model: &str,
        key: &str,
        base_url: &str,
        context_tokens: Option<u64>,
        image_tokens: Option<u64>,
    ) -> Result<Self, ModelError> {
        validate_endpoint(base_url)?;
        if context_tokens == Some(0) || image_tokens == Some(0) {
            return Err(ModelError::InvalidLimit);
        }
        ModelRef {
            backend: Backend::Gateway {
                base_url: base_url.to_owned(),
                // Reserve one fifth of the window, rounding the reserve up.
                context_token_limit: context_tokens.map(|n| (n - n.div_ceil(5)).max(1)),
                image_tokens,
            },
            model: model.to_owned(),
        }
        .bind(key)
    }

    /// Override the service origin for a trusted compatible deployment.
    ///
    /// Requests still use the bound model's profile and capabilities. The deployment
    /// must support its context window and request format. When the OpenAI Responses
    /// model enables explicit caching, this includes `prompt_cache_breakpoint` on
    /// replayed text, including tool results.
    pub fn with_base_url(mut self, value: &str) -> Result<Self, ModelError> {
        validate_endpoint(value)?;
        match &mut self.reference.backend {
            #[cfg(feature = "anthropic")]
            Backend::Anthropic { base_url } => *base_url = Some(value.to_owned()),
            #[cfg(feature = "openai")]
            Backend::Responses { base_url, .. } => *base_url = Some(value.to_owned()),
            #[cfg(feature = "gemini")]
            Backend::Interactions { base_url } => *base_url = Some(value.to_owned()),
            #[cfg(feature = "openai")]
            Backend::Gateway { base_url, .. } => *base_url = value.to_owned(),
        }
        Ok(self)
    }

    /// Ask OpenAI for its Daybreak Blue cyber access program on every request.
    pub fn with_daybreak_blue(mut self) -> Result<Self, ModelError> {
        match &mut self.reference.backend {
            #[cfg(feature = "openai")]
            Backend::Responses { daybreak_blue, .. } => {
                *daybreak_blue = true;
                Ok(self)
            }
            _ => Err(ModelError::UnsupportedAccessProgram),
        }
    }

    pub fn model(&self) -> &str {
        self.reference.model()
    }

    pub fn provider_name(&self) -> &'static str {
        self.reference.provider_name()
    }

    /// The agent loop uses this profile's context target unless the host
    /// sets an explicit `context_token_limit`. Native child windows apply
    /// the image token estimate automatically. Hosts building their own
    /// context strategy should apply `image_tokens` when present.
    /// Side calls may use smaller output caps.
    pub fn profile(&self) -> ProviderProfile {
        match self.reference.backend {
            #[cfg(feature = "anthropic")]
            Backend::Anthropic { .. } => self.anthropic_policy.agent_profile(self.model()),
            #[cfg(feature = "openai")]
            Backend::Responses { .. } => self.native_profile(),
            #[cfg(feature = "gemini")]
            Backend::Interactions { .. } => self.native_profile(),
            #[cfg(feature = "openai")]
            Backend::Gateway {
                context_token_limit,
                image_tokens,
                ..
            } => ProviderProfile {
                provider_name: self.provider_name(),
                context_token_limit,
                image_tokens,
                max_output_tokens: None,
            },
        }
    }

    #[cfg(any(feature = "openai", feature = "gemini"))]
    fn native_profile(&self) -> ProviderProfile {
        let context_token_limit = match (&self.reference.backend, self.model()) {
            #[cfg(feature = "openai")]
            (Backend::Responses { .. }, model) => {
                crate::responses::capabilities(model).context_token_limit
            }
            #[cfg(feature = "gemini")]
            (
                Backend::Interactions { .. },
                "gemini-4-carbon"
                | "gemini-4-neon"
                | "gemini-4-hydrogen"
                | "gemini-3.8-flash"
                | "gemini-3.7-flash"
                | "gemini-3.5-flash-lite",
            ) => Some(400_000),
            _ => None,
        };
        ProviderProfile {
            provider_name: self.provider_name(),
            context_token_limit,
            image_tokens: None,
            max_output_tokens: None,
        }
    }

    /// An uploader for this binding, or `None` when tool images travel inline.
    /// Obtain the store once per binding and clone it to reuse its HTTP client.
    pub fn file_store(&self) -> Option<crate::ProviderFileStore> {
        match &self.reference.backend {
            #[cfg(feature = "anthropic")]
            Backend::Anthropic { base_url } => Some(crate::ProviderFileStore::anthropic(
                &self.key,
                base_url.as_deref(),
            )),
            #[cfg(feature = "openai")]
            Backend::Gateway { .. } | Backend::Responses { .. } => None,
            #[cfg(feature = "gemini")]
            Backend::Interactions { .. } => None,
        }
    }

    pub fn agent(&self) -> Box<dyn Provider> {
        self.client(true)
    }

    pub fn side_call(&self) -> Box<dyn Provider> {
        self.client(false)
    }

    fn client(&self, _agent: bool) -> Box<dyn Provider> {
        match self.reference.backend {
            #[cfg(feature = "anthropic")]
            Backend::Anthropic { ref base_url } => {
                let mut client = crate::AnthropicProvider::new(&self.key, self.model());
                if let Some(url) = base_url {
                    client = client.with_base_url(url);
                }
                if self.anthropic_policy.uses_legacy_context() {
                    client = client.with_legacy_context();
                }
                if _agent {
                    client = self.anthropic_policy.agent(client);
                }
                Box::new(client)
            }
            #[cfg(feature = "openai")]
            Backend::Responses {
                ref base_url,
                daybreak_blue,
            } => {
                let mut client = crate::native::Native::<crate::responses::Responses>::new(
                    &self.key,
                    self.model(),
                    base_url.as_deref(),
                    self.profile(),
                );
                if daybreak_blue {
                    client.body_field = Some(crate::responses::daybreak_blue());
                }
                Box::new(client)
            }
            #[cfg(feature = "gemini")]
            Backend::Interactions { ref base_url } => {
                Box::new(crate::native::Native::<crate::gemini::Gemini>::new(
                    &self.key,
                    self.model(),
                    base_url.as_deref(),
                    self.profile(),
                ))
            }
            #[cfg(feature = "openai")]
            Backend::Gateway { ref base_url, .. } => {
                let config = crate::OpenAiConfig::new(base_url, &self.key, self.model());
                Box::new(crate::OpenAiProvider::with_config(config).with_profile(self.profile()))
            }
        }
    }

    /// Some models spend their entire short-answer allowance on reasoning.
    pub fn side_call_limit(&self, requested: u32) -> u64 {
        let minimum = match self.reference.backend {
            #[cfg(feature = "anthropic")]
            Backend::Anthropic { .. } => 1,
            #[cfg(feature = "openai")]
            Backend::Gateway { .. } | Backend::Responses { .. } => 1_024,
            #[cfg(feature = "gemini")]
            Backend::Interactions { .. } => 1_024,
        };
        u64::from(requested.max(minimum))
    }
}
