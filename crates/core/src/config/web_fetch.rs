//! WebFetch transport settings. Proxy, external readers, and browser fallback
//! are configuration-only: model input never chooses where a page request is
//! routed.
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::Path};

pub const DEFAULT_JINA_BASE: &str = "https://r.jina.ai/";
pub const DEFAULT_FIRECRAWL_BASE: &str = "https://api.firecrawl.dev/v1/scrape";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct WebFetchConfig {
    pub proxy: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Ordered external reader configuration stored in `<DATA_DIR>/config/settings.json`
/// under `"webFetch"`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct WebFetchSettings {
    /// When true (the default), falls back to driving the user's local Chrome
    /// (headless) via Playwright after direct HTTP and configured external
    /// readers fail.
    #[serde(default = "default_true")]
    pub playwright_fallback: bool,
    /// Optional explicit path to the local Chrome/Chromium binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chrome_path: Option<String>,
    /// Ordered list of external readers. `None` uses the default built-in Jina
    /// Reader (honoring `JINA_API_KEY`, `DEEPSEEK_CODE_JINA_ENGINE`, and
    /// `DEEPSEEK_CODE_WEB_READER_URL`). `Some([])` disables external readers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readers: Option<Vec<WebFetchReaderConfig>>,
}

impl Default for WebFetchSettings {
    fn default() -> Self {
        Self {
            playwright_fallback: true,
            chrome_path: None,
            readers: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum WebFetchReaderConfig {
    Jina {
        #[serde(default, rename = "baseUrl", skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        #[serde(default, rename = "apiKeyEnv", skip_serializing_if = "Option::is_none")]
        api_key_env: Option<String>,
        #[serde(default, rename = "apiKey", skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<String>,
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        headers: HashMap<String, String>,
    },
    Firecrawl {
        #[serde(default, rename = "baseUrl", skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        #[serde(default, rename = "apiKeyEnv", skip_serializing_if = "Option::is_none")]
        api_key_env: Option<String>,
        #[serde(default, rename = "apiKey", skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        headers: HashMap<String, String>,
    },
    Prefix {
        #[serde(rename = "baseUrl")]
        base_url: String,
        #[serde(default, rename = "apiKeyEnv", skip_serializing_if = "Option::is_none")]
        api_key_env: Option<String>,
        #[serde(default, rename = "apiKey", skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        headers: HashMap<String, String>,
    },
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn parse_env_bool(name: &str) -> Option<bool> {
    let raw = non_empty_env(name)?;
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

impl WebFetchReaderConfig {
    pub fn default_jina() -> Self {
        Self::Jina {
            base_url: non_empty_env("DEEPSEEK_CODE_WEB_READER_URL"),
            api_key_env: Some("JINA_API_KEY".to_owned()),
            api_key: None,
            engine: non_empty_env("DEEPSEEK_CODE_JINA_ENGINE"),
            headers: HashMap::new(),
        }
    }

    pub fn resolve_api_key(&self) -> Option<String> {
        let (inline, env_name, default_env) = match self {
            Self::Jina {
                api_key,
                api_key_env,
                ..
            } => (api_key.as_deref(), api_key_env.as_deref(), Some("JINA_API_KEY")),
            Self::Firecrawl {
                api_key,
                api_key_env,
                ..
            } => (
                api_key.as_deref(),
                api_key_env.as_deref(),
                Some("FIRECRAWL_API_KEY"),
            ),
            Self::Prefix {
                api_key,
                api_key_env,
                ..
            } => (api_key.as_deref(), api_key_env.as_deref(), None),
        };
        if let Some(key) = inline.map(str::trim).filter(|k| !k.is_empty()) {
            return Some(key.to_owned());
        }
        if let Some(env_name) = env_name.map(str::trim).filter(|n| !n.is_empty()) {
            return non_empty_env(env_name);
        }
        default_env.and_then(non_empty_env)
    }

    pub fn validate(&self) -> Result<()> {
        let base_url = match self {
            Self::Jina { base_url, .. } => base_url.as_deref().unwrap_or(DEFAULT_JINA_BASE),
            Self::Firecrawl { base_url, .. } => {
                base_url.as_deref().unwrap_or(DEFAULT_FIRECRAWL_BASE)
            }
            Self::Prefix { base_url, .. } => base_url.as_str(),
        };
        let parsed = reqwest::Url::parse(base_url.trim())
            .with_context(|| format!("Invalid WebFetch reader baseUrl: {base_url}"))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            bail!("WebFetch reader baseUrl must be an http(s) URL with a host: {base_url}");
        }
        Ok(())
    }
}

impl WebFetchSettings {
    /// Effective Playwright fallback switch (`DEEPSEEK_CODE_WEBFETCH_PLAYWRIGHT`
    /// env overrides `settings.json`).
    pub fn effective_playwright_fallback(&self) -> bool {
        parse_env_bool("DEEPSEEK_CODE_WEBFETCH_PLAYWRIGHT").unwrap_or(self.playwright_fallback)
    }

    /// Effective local Chrome path (`DEEPSEEK_CODE_WEBFETCH_CHROME_PATH` env
    /// overrides `settings.json`).
    pub fn effective_chrome_path(&self) -> Option<String> {
        non_empty_env("DEEPSEEK_CODE_WEBFETCH_CHROME_PATH").or_else(|| {
            self.chrome_path
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
        })
    }

    /// Ordered external reader chain. Defaults to built-in Jina Reader when
    /// `readers` is omitted in `settings.json`.
    pub fn effective_readers(&self) -> Vec<WebFetchReaderConfig> {
        match &self.readers {
            Some(list) => list.clone(),
            None => vec![WebFetchReaderConfig::default_jina()],
        }
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(readers) = &self.readers {
            for reader in readers {
                reader.validate()?;
            }
        }
        Ok(())
    }
}

pub fn load_settings(root: &Path) -> Result<WebFetchSettings> {
    let value = crate::services::shell_settings::document(root)?;
    let settings: WebFetchSettings = match value.get("webFetch") {
        Some(value) => {
            serde_json::from_value(value.clone()).context("Invalid webFetch settings")?
        }
        None => WebFetchSettings::default(),
    };
    settings.validate()?;
    Ok(settings)
}

pub fn save_settings(root: &Path, settings: &WebFetchSettings) -> Result<()> {
    settings.validate()?;
    let mut value = crate::services::shell_settings::document(root)?;
    value["webFetch"] = serde_json::to_value(settings)?;
    crate::services::shell_settings::save_document(root, &value)
}

pub fn set_playwright_fallback(root: &Path, enabled: bool) -> Result<()> {
    let mut settings = load_settings(root)?;
    settings.playwright_fallback = enabled;
    save_settings(root, &settings)
}

impl WebFetchConfig {
    /// The configured proxy without surrounding whitespace; blank means none.
    pub fn normalized_proxy(&self) -> Option<&str> {
        self.proxy
            .as_deref()
            .map(str::trim)
            .filter(|proxy| !proxy.is_empty())
    }

    /// Set or clear the proxy, keeping the previous value when validation fails.
    pub fn set_proxy(&mut self, value: &str) -> Result<()> {
        let trimmed = value.trim();
        if trimmed.is_empty()
            || matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "none" | "off" | "clear"
            )
        {
            self.proxy = None;
            return Ok(());
        }
        let candidate = Self {
            proxy: Some(trimmed.to_owned()),
        };
        candidate.validate()?;
        self.proxy = candidate.proxy;
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        let Some(proxy) = self.normalized_proxy() else {
            return Ok(());
        };
        if proxy.len() > 2048 {
            bail!("The WebFetch proxy URL is too long");
        }
        if proxy.chars().any(|c| c.is_control() || c.is_whitespace()) {
            bail!("The WebFetch proxy URL must not contain whitespace or control characters");
        }
        let url = reqwest::Url::parse(proxy).map_err(|_| {
            anyhow::anyhow!("The WebFetch proxy must be a valid URL such as http://127.0.0.1:10808")
        })?;
        if url.host_str().is_none() {
            bail!("The WebFetch proxy URL must include a host");
        }
        match url.scheme() {
            "http" | "https" => Ok(()),
            scheme @ ("socks5" | "socks5h" | "socks4") => bail!(
                "The WebFetch proxy scheme {scheme}:// is not supported; use an HTTP proxy address such as http://127.0.0.1:10808"
            ),
            scheme => bail!(
                "The WebFetch proxy scheme {scheme}:// is not supported; use http:// or https://, for example http://127.0.0.1:10808"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_no_proxy() {
        let config = WebFetchConfig::default();
        assert_eq!(config, WebFetchConfig { proxy: None });
        assert_eq!(config.normalized_proxy(), None);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn old_config_deserializes_with_web_fetch_defaults() {
        let config: crate::config::AppConfig = serde_json::from_str(r#"{"providers":[]}"#).unwrap();
        assert_eq!(config.web_fetch, WebFetchConfig::default());
        assert_eq!(config.web_fetch.normalized_proxy(), None);
    }

    #[test]
    fn set_proxy_trims_clears_and_keeps_the_previous_value_on_error() {
        let mut config = WebFetchConfig::default();
        config.set_proxy("  http://127.0.0.1:10808  ").unwrap();
        assert_eq!(config.normalized_proxy(), Some("http://127.0.0.1:10808"));

        assert!(config.set_proxy("socks5://127.0.0.1:1080").is_err());
        assert_eq!(
            config.normalized_proxy(),
            Some("http://127.0.0.1:10808"),
            "a rejected value must not discard the saved proxy"
        );

        for clear in ["", "   ", "none", "OFF", "Clear"] {
            config.set_proxy(clear).unwrap();
            assert_eq!(config.proxy, None, "{clear:?}");
        }
    }

    #[test]
    fn accepts_http_loopback_and_rejects_socks() {
        let config = WebFetchConfig {
            proxy: Some("http://127.0.0.1:10808".into()),
        };
        assert!(config.validate().is_ok());
        assert!(WebFetchConfig {
            proxy: Some("https://proxy.example:8443".into()),
        }
        .validate()
        .is_ok());
        for proxy in [
            "socks5://127.0.0.1:1080",
            "socks5h://127.0.0.1:1080",
            "socks4://127.0.0.1:1080",
        ] {
            let error = WebFetchConfig {
                proxy: Some(proxy.into()),
            }
            .validate()
            .unwrap_err()
            .to_string();
            assert!(error.contains("socks"), "{error}");
            assert!(error.contains("http://127.0.0.1:10808"), "{error}");
        }
        for proxy in [
            "http://",
            "not a url",
            "http://exa mple.com",
            "http://exa\nmple.com",
        ] {
            assert!(
                WebFetchConfig {
                    proxy: Some(proxy.into())
                }
                .validate()
                .is_err(),
                "{proxy:?}"
            );
        }
        assert!(WebFetchConfig {
            proxy: Some(format!("http://{}/", "a".repeat(2050))),
        }
        .validate()
        .is_err());
    }

    #[test]
    fn web_fetch_settings_roundtrip_and_readers_validation() {
        let dir = tempfile::tempdir().unwrap();
        let initial = load_settings(dir.path()).unwrap();
        assert!(initial.playwright_fallback);
        assert!(initial.readers.is_none());
        assert_eq!(initial.effective_readers().len(), 1);

        set_playwright_fallback(dir.path(), false).unwrap();
        let after_off = load_settings(dir.path()).unwrap();
        assert!(!after_off.playwright_fallback);

        set_playwright_fallback(dir.path(), true).unwrap();
        let after_toggle = load_settings(dir.path()).unwrap();
        assert!(after_toggle.playwright_fallback);

        let custom = WebFetchSettings {
            playwright_fallback: true,
            chrome_path: Some("/usr/bin/google-chrome".into()),
            readers: Some(vec![
                WebFetchReaderConfig::Jina {
                    base_url: None,
                    api_key_env: Some("JINA_API_KEY".into()),
                    api_key: None,
                    engine: Some("browser".into()),
                    headers: HashMap::new(),
                },
                WebFetchReaderConfig::Firecrawl {
                    base_url: None,
                    api_key_env: Some("FIRECRAWL_API_KEY".into()),
                    api_key: None,
                    headers: HashMap::new(),
                },
                WebFetchReaderConfig::Prefix {
                    base_url: "https://reader.example.com/".into(),
                    api_key_env: None,
                    api_key: None,
                    headers: HashMap::new(),
                },
            ]),
        };
        save_settings(dir.path(), &custom).unwrap();
        let reloaded = load_settings(dir.path()).unwrap();
        assert_eq!(reloaded, custom);
        assert_eq!(reloaded.effective_readers().len(), 3);

        let invalid = WebFetchSettings {
            playwright_fallback: false,
            chrome_path: None,
            readers: Some(vec![WebFetchReaderConfig::Prefix {
                base_url: "ftp://bad.example.com/".into(),
                api_key_env: None,
                api_key: None,
                headers: HashMap::new(),
            }]),
        };
        assert!(invalid.validate().is_err());
    }
}
