//! Where the Messages API requests are sent.

use simulacra_types::ProviderError;
use url::{Host, Url};

const DEFAULT_URL: &str = "https://api.anthropic.com/v1/messages";
const DEFAULT_HOST: &str = "api.anthropic.com";
const DEFAULT_PORT: u16 = 443;

pub(super) struct Endpoint {
    pub url: String,
    pub host: String,
    pub port: u16,
}

/// The endpoint for an optional base URL: `<base_url>/v1/messages`, keeping
/// the base URL's own path.
pub(super) fn resolve(base_url: Option<&str>) -> Result<Endpoint, ProviderError> {
    let Some(base_url) = base_url else {
        return Ok(Endpoint {
            url: DEFAULT_URL.to_owned(),
            host: DEFAULT_HOST.to_owned(),
            port: DEFAULT_PORT,
        });
    };
    let mut url = Url::parse(base_url)
        .map_err(|e| ProviderError::Other(format!("invalid Anthropic base URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ProviderError::Other(
            "the Anthropic base URL must use http or https".to_owned(),
        ));
    }
    // The error text must not echo a credential, so name neither part.
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ProviderError::Other(
            "the Anthropic base URL must not carry credentials; use the api key".to_owned(),
        ));
    }
    let host = match url.host() {
        Some(Host::Domain(name)) => name.to_owned(),
        Some(Host::Ipv4(addr)) => addr.to_string(),
        Some(Host::Ipv6(addr)) => addr.to_string(),
        None => {
            return Err(ProviderError::Other(
                "the Anthropic base URL has no host".to_owned(),
            ));
        }
    };
    let port = url
        .port_or_known_default()
        .ok_or_else(|| ProviderError::Other("the Anthropic base URL has no port".to_owned()))?;
    let path = format!("{}/v1/messages", url.path().trim_end_matches('/'));
    url.set_path(&path);
    Ok(Endpoint {
        url: url.to_string(),
        host,
        port,
    })
}
