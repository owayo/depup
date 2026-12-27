//! 公開 Docker Hub のタグを照会する。ワークフローに書かれたホストへは接続しない。

use super::HttpClient;
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::{OnceCell, Semaphore};

fn is_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    })
}

#[derive(Debug)]
pub(crate) struct Image<'a> {
    /// フィルタと書き戻しには、レジストリ名の有無など元の表記を使う。
    pub name: &'a str,
    pub tag: &'a str,
    pub digest: Option<&'a str>,
    namespace: &'a str,
    repository: &'a str,
}

impl<'a> Image<'a> {
    pub fn parse(value: &'a str) -> Result<Self, &'static str> {
        static COMPONENT: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[a-z0-9]+(?:(?:[._]|__|-+)[a-z0-9]+)*$").unwrap());
        static TAG: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,127}$").unwrap());

        if value.contains("${{") {
            return Err("container image contains an expression");
        }
        let (tagged, digest) = match value.split_once('@') {
            None => (value, None),
            Some((tagged, digest)) if is_digest(digest) => (tagged, Some(digest)),
            Some(_) => return Err("invalid or unsupported image digest"),
        };
        let (name, tag) = match tagged.rsplit_once(':') {
            Some((name, tag)) if !tag.contains('/') => (name, tag),
            _ if digest.is_some() => return Err("digest has no tag to refresh"),
            _ => (tagged, "latest"),
        };
        let path = match name.split_once('/') {
            Some(("docker.io" | "index.docker.io", path)) => path,
            Some((host, _)) if host == "localhost" || host.contains(['.', ':']) => {
                return Err("unsupported registry (only public Docker Hub images are supported)");
            }
            _ => name,
        };
        let (namespace, repository) = path.split_once('/').unwrap_or(("library", path));
        if path.len() > 255
            || !COMPONENT.is_match(namespace)
            || !COMPONENT.is_match(repository)
            || !TAG.is_match(tag)
        {
            return Err("invalid Docker Hub image name or tag");
        }
        Ok(Self {
            name,
            tag,
            digest,
            namespace,
            repository,
        })
    }
}

#[derive(Deserialize)]
pub(crate) struct HubTag {
    name: String,
    // 複数アーキテクチャの場合もタグ全体の digest を使い、images[] の個別の版は選ばない。
    pub digest: String,
    tag_last_pushed: Option<String>,
}

impl HubTag {
    pub fn pushed_at(&self) -> Option<DateTime<Utc>> {
        self.tag_last_pushed.as_ref()?.parse().ok()
    }
}

pub(crate) const MAX_IMAGE_LOOKUPS: usize = 4;

type SharedTag = Arc<OnceCell<Result<Arc<HubTag>, String>>>;

pub(crate) struct DockerHub<'a> {
    client: &'a HttpClient,
    api: &'a str,
    tags: Mutex<HashMap<String, SharedTag>>,
    limit: Semaphore,
}

impl<'a> DockerHub<'a> {
    pub fn new(client: &'a HttpClient) -> Self {
        Self {
            client,
            api: "https://hub.docker.com",
            tags: Mutex::default(),
            limit: Semaphore::new(MAX_IMAGE_LOOKUPS),
        }
    }

    #[cfg(test)]
    pub fn for_test(client: &'a HttpClient, api: &'a str) -> Self {
        Self {
            api,
            ..Self::new(client)
        }
    }

    /// 同じタグの全出現箇所に対し、1 回の応答から日付とダイジェストを決める。
    pub async fn lookup(&self, image: &Image<'_>) -> Result<Arc<HubTag>, String> {
        let url = format!(
            "{}/v2/namespaces/{}/repositories/{}/tags/{}",
            self.api, image.namespace, image.repository, image.tag
        );
        // 同じ URL を待つ側は並行枠を使わない。失敗も実行中は同じ結果を返す。
        let entry = self
            .tags
            .lock()
            .unwrap()
            .entry(url.clone())
            .or_default()
            .clone();
        entry
            .get_or_init(|| async {
                let _permit = self.limit.acquire().await.unwrap();
                let tag = self
                    .client
                    .get_json::<HubTag>(&url, image.name, "Docker Hub")
                    .await
                    .map_err(|e| e.to_string())?;
                if tag.name != image.tag || !is_digest(&tag.digest) {
                    return Err(
                        "Docker Hub returned a different tag or invalid SHA-256 digest".into(),
                    );
                }
                Ok(Arc::new(tag))
            })
            .await
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_only_docker_hub_paths_and_preserves_tag_case() {
        for name in [
            "node",
            "library/node",
            "docker.io/node",
            "index.docker.io/library/node",
        ] {
            let value = format!("{name}:22-Alpine");
            let image = Image::parse(&value).unwrap();
            assert_eq!(image.name, name);
            assert_eq!(
                (image.namespace, image.repository, image.tag),
                ("library", "node", "22-Alpine")
            );
        }
        let image = Image::parse("docker.io/team/db-server").unwrap();
        assert_eq!(
            (image.namespace, image.repository, image.tag),
            ("team", "db-server", "latest")
        );
    }

    #[test]
    fn rejects_paths_outside_the_tag_api_and_digests_without_a_tag() {
        for value in [
            "../node:22",
            "docker.io/team/../db:1",
            "team/db:1?x",
            "node:%32",
            "node:22#fragment",
            "https://example.org/team/db:16",
            "example.org/db",
            "localhost/db:1",
            "127.0.0.1:5000/db",
            "node:",
            "node:22@sha256:abc",
            "node@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(Image::parse(value).is_err(), "{value}");
        }
    }
}
