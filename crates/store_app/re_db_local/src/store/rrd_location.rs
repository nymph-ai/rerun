use std::path::{Path, PathBuf};

use re_async::AsyncReadAt;

/// Where an RRD is read from.
#[derive(Clone, Debug)]
pub enum RrdLocation {
    File(PathBuf),

    #[cfg(all(feature = "s3", not(target_arch = "wasm32")))]
    S3(super::s3::S3Object),
}

impl From<&Path> for RrdLocation {
    fn from(path: &Path) -> Self {
        Self::File(path.to_owned())
    }
}

impl std::fmt::Display for RrdLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(path) => path.display().fmt(f),
            #[cfg(all(feature = "s3", not(target_arch = "wasm32")))]
            Self::S3(object) => object.url().fmt(f),
        }
    }
}

impl RrdLocation {
    /// A reader that fetches the bytes that it is asked for.
    #[cfg_attr(
        not(target_arch = "wasm32"),
        expect(
            clippy::unused_async,
            reason = "opening a file is only asynchronous on wasm"
        )
    )]
    pub async fn open(&self) -> std::io::Result<Box<dyn AsyncReadAt>> {
        match self {
            Self::File(path) => cfg_select! {
                target_arch = "wasm32" => Ok(Box::new(re_web::fs::File::open(path).await?)),
                _ => {
                    // TODO(tokio-rs/tokio#1529): positional reads block the reactor; use `std::fs::File`
                    // until an async positional file API lands (or push reads to `spawn_blocking`).
                    Ok(Box::new(std::fs::File::open(path)?))
                }
            },
            #[cfg(all(feature = "s3", not(target_arch = "wasm32")))]
            Self::S3(object) => Ok(Box::new(object.clone())),
        }
    }
}
