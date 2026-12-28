use std::path::PathBuf;
use std::str::FromStr;

use re_protos::EntryName;

#[derive(Debug, Clone)]
pub struct NamedPath {
    pub name: Option<String>,
    pub path: PathBuf,
}

#[cfg(all(feature = "s3", not(target_arch = "wasm32")))]
impl NamedPath {
    /// The url, if this is an `s3://` prefix and not a local path.
    pub fn s3_url(&self) -> Option<url::Url> {
        let url = url::Url::parse(self.path.to_str()?).ok()?;
        (url.scheme() == crate::store::s3::SCHEME).then_some(url)
    }
}

/// A named collection of paths.
#[derive(Debug, Clone)]
pub struct NamedPathCollection {
    pub name: EntryName,
    pub paths: Vec<PathBuf>,
}

impl FromStr for NamedPath {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some((name, path)) = s.split_once('=') {
            Ok(Self {
                name: Some(name.to_owned()),
                path: PathBuf::from(path),
            })
        } else {
            Ok(Self {
                name: None,
                path: PathBuf::from(s),
            })
        }
    }
}
