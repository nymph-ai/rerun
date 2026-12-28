//! RRD files in S3 and S3-compatible object stores.
//!
//! Chunks are fetched on demand with range requests, so serving a recording needs neither a local
//! copy nor its whole size in memory.
//!
//! Credentials, region and endpoint come from the usual `AWS_*` environment variables, see
//! [`AmazonS3Builder::from_env`].

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use futures::{StreamExt as _, TryStreamExt as _};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path as ObjectPath;
use object_store::{GetOptions, GetRange, ObjectMeta, ObjectStore, ObjectStoreExt as _};
use parking_lot::Mutex;
use re_span::Span;
use url::Url;

pub const SCHEME: &str = "s3";

/// Reads longer than this are split into parts that are fetched at the same time, because a single
/// connection to a distant bucket is slow to get up to speed.
const PART_LEN: u64 = 1024 * 1024;

/// How many parts of one read are in flight at once.
const PARALLEL_PARTS: usize = 8;

/// One object, pinned to the version it had when it was found.
#[derive(Clone, Debug)]
pub struct S3Object {
    store: Arc<dyn ObjectStore>,
    url: Url,
    key: ObjectPath,
    size: u64,

    /// Reads fail if the object was replaced since, because the offsets of its manifest would then
    /// point into another file.
    e_tag: Option<String>,
}

impl S3Object {
    /// Looks up the object at `url`, without reading it.
    pub async fn find(url: &Url) -> io::Result<Self> {
        let store = bucket(url)?;
        let key = key(url)?;
        let meta = store.head(&key).await?;
        Ok(Self::new(store, url.clone(), meta))
    }

    fn new(store: Arc<dyn ObjectStore>, url: Url, meta: ObjectMeta) -> Self {
        Self {
            store,
            url,
            key: meta.location,
            size: meta.size,
            e_tag: meta.e_tag,
        }
    }

    /// One range request. The range must not be empty.
    async fn get(&self, range: std::ops::Range<u64>) -> io::Result<bytes::Bytes> {
        let len = range.end - range.start;
        let options = GetOptions {
            range: Some(GetRange::Bounded(range)),
            if_match: self.e_tag.clone(),
            ..Default::default()
        };
        let bytes = self
            .store
            .get_opts(&self.key, options)
            .await?
            .bytes()
            .await?;

        if bytes.len() as u64 != len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("asked for {len} bytes, got {}", bytes.len()),
            ));
        }
        Ok(bytes)
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn size(&self) -> u64 {
        self.size
    }
}

#[async_trait::async_trait]
impl re_async::AsyncReadAt for S3Object {
    async fn read_exact_at(&self, span: Span<u64>) -> io::Result<bytes::Bytes> {
        let end = span
            .start
            .checked_add(span.len)
            .filter(|&end| end <= self.size)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "read past end of object")
            })?;
        if span.len == 0 {
            // An empty range cannot be expressed in an HTTP range request.
            return Ok(bytes::Bytes::new());
        }

        if span.len <= PART_LEN {
            return self.get(span.start..end).await;
        }

        let parts = (span.start..end)
            .step_by(PART_LEN as usize)
            .map(|start| self.get(start..end.min(start + PART_LEN)));
        let parts: Vec<bytes::Bytes> = futures::stream::iter(parts)
            .buffered(PARALLEL_PARTS)
            .try_collect()
            .await?;
        Ok(parts.concat().into())
    }

    async fn size(&self) -> io::Result<u64> {
        Ok(self.size)
    }
}

/// Every `.rrd` object under the prefix `url`, at any depth, in key order.
pub async fn list_rrds(url: &Url) -> io::Result<Vec<S3Object>> {
    list_rrds_in(bucket(url)?, url).await
}

async fn list_rrds_in(store: Arc<dyn ObjectStore>, url: &Url) -> io::Result<Vec<S3Object>> {
    let prefix = key(url)?;
    let mut metas: Vec<ObjectMeta> = store
        .list(Some(&prefix))
        .try_filter(|meta| {
            let is_rrd = meta
                .location
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("rrd"));
            std::future::ready(is_rrd)
        })
        .try_collect()
        .await?;
    metas.sort_by(|a, b| a.location.cmp(&b.location));

    metas
        .into_iter()
        .map(|meta| {
            let object_url = url_of(url, &meta.location)?;
            Ok(S3Object::new(Arc::clone(&store), object_url, meta))
        })
        .collect()
}

fn key(url: &Url) -> io::Result<ObjectPath> {
    ObjectPath::from_url_path(url.path()).map_err(|err| invalid(url, err))
}

/// The url of the object `key` in the bucket of `url`. The inverse of [`key`].
fn url_of(url: &Url, key: &ObjectPath) -> io::Result<Url> {
    let mut object_url = url.clone();
    object_url
        .path_segments_mut()
        .map_err(|()| invalid(url, "no bucket"))?
        .clear()
        .extend(key.as_ref().split('/'));
    Ok(object_url)
}

fn invalid(url: &Url, err: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("invalid S3 URL {url}: {err}"),
    )
}

/// The client for the bucket of `url`. There is one per bucket, so that all of its objects share
/// connections and credentials.
fn bucket(url: &Url) -> io::Result<Arc<dyn ObjectStore>> {
    static BUCKETS: Mutex<BTreeMap<String, Arc<AmazonS3>>> = Mutex::new(BTreeMap::new());

    let name = url
        .host_str()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| invalid(url, "no bucket"))?;

    let mut buckets = BUCKETS.lock();
    if let Some(store) = buckets.get(name) {
        return Ok(Arc::clone(store) as _);
    }
    let store = Arc::new(
        AmazonS3Builder::from_env()
            .with_bucket_name(name)
            .build()
            .map_err(|err| invalid(url, err))?,
    );
    buckets.insert(name.to_owned(), Arc::clone(&store));
    Ok(store)
}

#[cfg(test)]
mod tests {
    use object_store::memory::InMemory;
    use re_async::AsyncReadAt as _;

    use super::*;

    fn span(start: u64, len: u64) -> Span<u64> {
        Span { start, len }
    }

    async fn store_with(keys: &[&str]) -> Arc<dyn ObjectStore> {
        let store = InMemory::new();
        for key in keys {
            store
                .put(&ObjectPath::from(*key), "0123456789".into())
                .await
                .expect("put");
        }
        Arc::new(store)
    }

    fn url(url: &str) -> Url {
        Url::parse(url).expect("valid url")
    }

    #[tokio::test]
    async fn lists_only_rrds_under_the_prefix() {
        let store = store_with(&[
            "shows/b.rrd",
            "shows/a.RRD",
            "shows/old/c d.rrd",
            "shows/notes.txt",
            "shows2/other.rrd",
        ])
        .await;
        for prefix in ["s3://bucket/shows", "s3://bucket/shows/"] {
            let found = list_rrds_in(Arc::clone(&store), &url(prefix))
                .await
                .expect("list");
            let urls: Vec<_> = found.iter().map(|object| object.url().as_str()).collect();
            assert_eq!(
                urls,
                [
                    "s3://bucket/shows/a.RRD",
                    "s3://bucket/shows/b.rrd",
                    "s3://bucket/shows/old/c%20d.rrd",
                ]
            );
        }
    }

    #[test]
    fn url_and_key_round_trip() {
        for name in ["a/b.rrd", "a b/c.rrd", "100%/x?y#z.rrd", "ü/ö.rrd"] {
            let object_key = ObjectPath::parse(name).expect("valid key");
            let object_url = url_of(&url("s3://bucket/prefix"), &object_key).expect("url");
            assert_eq!(object_url.host_str(), Some("bucket"));
            assert_eq!(key(&object_url).expect("key"), object_key, "{object_url}");
        }
    }

    #[tokio::test]
    async fn reads_exact_ranges_and_refuses_others() {
        let store = store_with(&["a.rrd"]).await;
        let object = list_rrds_in(store, &url("s3://bucket"))
            .await
            .expect("list")
            .remove(0);

        assert_eq!(object.size(), 10);
        assert_eq!(object.read_exact_at(span(2, 3)).await.expect("read"), "234");
        assert_eq!(object.read_exact_at(span(10, 0)).await.expect("read"), "");
        for out_of_bounds in [span(8, 3), span(u64::MAX, 1)] {
            let err = object
                .read_exact_at(out_of_bounds)
                .await
                .expect_err("out of bounds");
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[tokio::test]
    async fn long_reads_are_put_together_in_order() {
        let content: Vec<u8> = (0..PART_LEN * 10 + 7).map(|i| (i % 251) as u8).collect();
        let store = InMemory::new();
        store
            .put(&ObjectPath::from("a.rrd"), content.clone().into())
            .await
            .expect("put");
        let object = list_rrds_in(Arc::new(store), &url("s3://bucket"))
            .await
            .expect("list")
            .remove(0);

        for (start, len) in [
            (0, content.len() as u64),
            (3, PART_LEN),
            (5, PART_LEN + 1),
            (PART_LEN - 1, PART_LEN * 9),
        ] {
            let read = object.read_exact_at(span(start, len)).await.expect("read");
            assert_eq!(read, content[start as usize..(start + len) as usize]);
        }
    }

    #[tokio::test]
    async fn a_replaced_object_is_not_read_with_the_old_offsets() {
        let store = store_with(&["a.rrd"]).await;
        let object = list_rrds_in(Arc::clone(&store), &url("s3://bucket"))
            .await
            .expect("list")
            .remove(0);
        store
            .put(&ObjectPath::from("a.rrd"), "abcdefghij".into())
            .await
            .expect("put");
        object
            .read_exact_at(span(0, 4))
            .await
            .expect_err("the object was replaced");
    }
}
