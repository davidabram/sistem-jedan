use std::io;
use std::path::PathBuf;

use reqwest::Url;
use serde::Deserialize;

pub(super) const MAX_TIMEOUT_SECONDS: u64 = 3600;

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("usage: sistem-jedan [CONFIG_PATH | --sandbox-selftest]")]
    Usage,
    #[error("cannot locate the configuration file; pass its path or set HOME")]
    NoPath,
    #[error("failed to read {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("invalid configuration in {}: {message}", path.display())]
    Invalid { path: PathBuf, message: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub(super) provider: Provider,
    #[serde(default)]
    pub(super) execution: Execution,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Provider {
    pub(super) endpoint: String,
    pub(super) model: String,
    pub(super) api_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(super) struct Execution {
    pub(super) timeout_seconds: u64,
}

impl Default for Execution {
    fn default() -> Self {
        Self {
            timeout_seconds: 30,
        }
    }
}

pub(super) fn load() -> Result<Config, Error> {
    let mut args = std::env::args_os().skip(1);
    let path = match (args.next(), args.next()) {
        (None, _) => default_path().ok_or(Error::NoPath)?,
        (Some(path), None) => PathBuf::from(path),
        (Some(_), Some(_)) => return Err(Error::Usage),
    };
    let source = std::fs::read_to_string(&path).map_err(|source| Error::Read {
        path: path.clone(),
        source,
    })?;
    parse(&source).map_err(|message| Error::Invalid { path, message })
}

fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?;
    Some(base.join("sistem-jedan/config.toml"))
}

fn parse(source: &str) -> Result<Config, String> {
    let config: Config = toml::from_str(source).map_err(|error| match error.span() {
        Some(span) => {
            let line = source[..span.start].matches('\n').count() + 1;
            format!("line {line}: {}", error.message())
        }
        None => error.message().to_owned(),
    })?;
    let provider = &config.provider;
    if !Url::parse(&provider.endpoint).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
    }) {
        return Err("provider.endpoint must be an https URL without credentials".to_owned());
    }
    if provider.model.trim().is_empty() {
        return Err("provider.model must not be empty".to_owned());
    }
    if provider.api_key.is_empty() || !provider.api_key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("provider.api_key must be non-empty printable ASCII".to_owned());
    }
    if !(1..=MAX_TIMEOUT_SECONDS).contains(&config.execution.timeout_seconds) {
        return Err(format!(
            "execution.timeout_seconds must be between 1 and {MAX_TIMEOUT_SECONDS}"
        ));
    }
    Ok(config)
}
