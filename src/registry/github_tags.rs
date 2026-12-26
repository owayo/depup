//! Swift Package Manager と GitHub Actions 用 GitHub Tags API アダプタ
//!
//! GitHub Tags API からパッケージバージョン情報を取得する。
//! API エンドポイント: https://api.github.com/repos/{owner}/{repo}/tags
//!
//! タグの一覧には公開日が無い。age の判定に要る版だけ、Release の公開日
//! (`/releases/tags/{tag}`) か、Release の無い注釈付きタグの日時 (`/git/tags/{sha}`) を
//! 取得する (`fetch_release_date`)。
//!
//! 認証: GITHUB_TOKEN または GH_TOKEN 環境変数による任意認証。
//! 非 GitHub URL はマニフェストパーサレベルでスキップされる。

use crate::domain::Language;
use crate::error::RegistryError;
use crate::parser::{SwiftVersionParser, VersionParser};
use crate::registry::client::map_status_error;
use crate::registry::{HttpClient, RegistryAdapter, is_valid_registry_id_segment};
use crate::update::VersionInfo;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::sync::Mutex;

/// GitHub API のベース URL
const GITHUB_API_URL: &str = "https://api.github.com";

/// 1 ページあたりのタグ取得件数 (GitHub API の上限値)
const TAGS_PER_PAGE: usize = 100;

/// Swift では多数のスナップショットの後に初めて番号のタグが現れることがある。
/// 一覧を最後まで取得できないときの扱いと、API の消費を抑える上限を用途で分ける。
enum TagConsumer {
    Swift,
    Actions,
}

/// タグ名から SPM が受理する semver バージョンを取り出す ('v' / 'V' プレフィックスは任意)
///
/// SPM は semver 2.0.0 準拠のため、`v1.0.0-beta.1` のようなプレリリース識別子付きタグや
/// `1.0.0+build.123` のようなビルドメタデータ付きタグを持ちうる。これらも取得対象に含め、
/// 安定版/プレリリースの選別は他レジストリ (npm/PyPI/crates.io 等) と同様に
/// `UpdateJudge::stable_candidates` へ委ねる。デフォルトでは安定版利用者がプレリリースへ
/// 誤更新されないよう judge がフィルタし、現在版がプレリリースの場合のみ候補に残す。
///
/// 受理判定は `Package.swift` 側と同じ `SwiftVersionParser` へ委譲し、SPM の Version の
/// 定義を 1 箇所に集約する。以前は取得側とマニフェスト側で semver の正規表現を二重管理して
/// おり、取得側だけが数値識別子の先頭ゼロを許していた。`2024.01.15` のような CalVer タグは
/// SPM の `Version` (semver 2.0.0 厳格パース) では invalid だが `2024 > 1` のため semver
/// タグと混在するリポジトリでは必ず最新候補として選ばれ、`swift build` が
/// `Invalid semantic version string` で manifest ごと読めなくなる版を書き込んでいた。
///
/// ただし **タグ表を作るとき** の SPM は 2 セグメントのコアを許す。
/// `swift-package-manager` の `Version+Extensions.swift` の `init?(tag:)` は
/// `usesLenientParsing: true` で `Version` を組み立てており、`swift-tools-support-core` の
/// `Version.swift` が `versionCoreIdentifiers.count == 3 ||
/// (usesLenientParsing && versionCoreIdentifiers.count == 2)` を許可して patch を 0 と
/// みなす。つまり `v2.5` / `0.6` のようなタグは SPM から見て `2.5.0` / `0.6.0` として
/// 解決できる (`ReactiveCocoa/ReactiveCocoa` / `Moya/Moya` / `mxcl/PromiseKit` が該当)。
/// 取得側でこれを落とすと候補が 1 件も無いまま `AlreadyLatest` になり、警告もなく更新を
/// 取りこぼす。そこで **取得側だけ** SPM に合わせて `X.Y` → `X.Y.0` へ正規化してから
/// 積む。`Package.swift` 側の version requirement は 3 セグメント必須のままなので
/// (`SwiftVersionParser` は変更しない)、正規化後の値は書き戻しでもそのまま通る。
fn extract_semver_tag(tag: &str) -> Option<String> {
    let version = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    // パーサは前後の空白を許容するが、タグ名では空白付きの形を受理しない。
    // 取得側だけ余分な形を通すと、書き戻し時にマニフェスト側と食い違う
    if version.trim() != version {
        return None;
    }
    if SwiftVersionParser.parse(version).is_some() {
        return Some(version.to_string());
    }
    // SPM の lenient parsing 相当。正規化後も最終判定は SwiftVersionParser に委ねるため、
    // 先頭ゼロ (`1.02` → `1.02.0`) やプレリリース識別子の規則は既存のまま変わらない
    let normalized = normalize_lenient_two_segment_core(version)?;
    if SwiftVersionParser.parse(&normalized).is_some() {
        return Some(normalized);
    }
    None
}

/// バージョンコアが 2 セグメント (`X.Y`) のタグを `X.Y.0` へ正規化する。
///
/// semver のコアは最初の `-` (プレリリース) か `+` (ビルドメタデータ) の手前までなので、
/// 識別子部分はそのまま後ろに繋ぎ直す (`2.5-beta.1` → `2.5.0-beta.1`)。
/// コアが 2 セグメントでなければ `None` (正規化の対象外)。
fn normalize_lenient_two_segment_core(version: &str) -> Option<String> {
    let core_end = version.find(['-', '+']).unwrap_or(version.len());
    let core = &version[..core_end];
    if core.split('.').count() != 2 {
        return None;
    }
    Some(format!("{}.0{}", core, &version[core_end..]))
}

/// ある版に対して SPM が使うタグ
#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceTag {
    name: String,
    /// SPM の規則で順位の同じ別のタグがあり、SPM がどちらを使うか決まらない
    ambiguous: bool,
}

/// タグ名の一覧を候補リストへ積み、版ごとに SPM が使うタグ (`tags`) を記録する。
///
/// 重複排除の状態 (`tags`) は呼び出し側が持つ。ページをまたいで同じバージョンへ
/// 正規化されるタグ (`1.2` と `1.2.0`) が現れうるため、ページ単位では判定できない。
/// SPM も `Git.convertTagsToVersionMap` で `[Version: [String]]` としてタグを束ねており、
/// 同じ `Version` に解決される複数のタグを 1 つの候補として扱う。
fn collect_tag_versions<I>(
    tag_names: I,
    tags: &mut HashMap<String, SourceTag>,
    versions: &mut Vec<VersionInfo>,
) where
    I: IntoIterator<Item = String>,
{
    for name in tag_names {
        // タグ名から semver を抽出 (SPM が読めない形のタグはここで落とす)
        let Some(version) = extract_semver_tag(&name) else {
            continue;
        };
        match tags.get_mut(&version) {
            Some(tag) => match spm_tag_rank(&name).cmp(&spm_tag_rank(&tag.name)) {
                std::cmp::Ordering::Greater => {
                    *tag = SourceTag {
                        name,
                        ambiguous: false,
                    }
                }
                std::cmp::Ordering::Equal if name != tag.name => tag.ambiguous = true,
                _ => {}
            },
            None => {
                tags.insert(
                    version.clone(),
                    SourceTag {
                        name,
                        ambiguous: false,
                    },
                );
                // GitHub Tags API はリリース日を返さない。
                // 日付不明を実在する公開日時として表示しない。
                versions.push(VersionInfo::undated(version));
            }
        }
    }
}

/// 同じ版になるタグの中で SPM が使うタグの順位 (大きい方を使う)。SPM は `.` で区切った
/// 数の多いタグを選び、同じなら小文字の `v` で始まらないタグを選ぶ
/// (`SourceControlPackageContainer`)。順位が同じ組 (`V1.0.0` と `1.0.0` など) は、
/// SPM がどちらを使うか決まらない。
fn spm_tag_rank(tag: &str) -> (usize, bool) {
    (tag.split('.').count(), !tag.starts_with('v'))
}

/// GitHub Tags API アダプタ
pub struct GitHubTagsAdapter {
    client: HttpClient,
    token: Option<String>,
    /// API の起点 (テストではローカルのサーバへ差し替える)
    api_url: String,
    /// パッケージ → 正規化した版 → SPM が使うタグ。公開日はタグ名で問い合わせる
    source_tags: Mutex<HashMap<String, HashMap<String, SourceTag>>>,
}

/// GitHub API レスポンスのタグ情報
#[derive(Debug, Deserialize)]
struct GitHubTag {
    name: String,
}

/// `GET /repos/{owner}/{repo}/releases/tags/{tag}` のうち使う部分。公開前の Release
/// (draft) は返らず、`published_at` が無いこともある
#[derive(Debug, Deserialize)]
struct GitHubRelease {
    published_at: Option<String>,
}

/// `GET /repos/{owner}/{repo}/git/ref/tags/{tag}` のうち使う部分
#[derive(Debug, Deserialize)]
struct GitHubReference {
    object: GitHubObject,
}

#[derive(Debug, Deserialize)]
struct GitHubObject {
    /// `tag` (注釈付きタグ) か `commit` (軽量タグ)
    #[serde(rename = "type")]
    kind: String,
    sha: String,
}

/// `GET /repos/{owner}/{repo}/git/tags/{sha}` のうち使う部分
#[derive(Debug, Deserialize)]
struct GitHubTagObject {
    tagger: Option<GitHubTagger>,
    object: Option<GitHubObject>,
}

#[derive(Debug, Deserialize)]
struct GitHubTagger {
    date: String,
}

/// 環境変数の候補列から実際に使うトークンを選ぶ。
///
/// `std::env::var` は「セット済みだが空文字」に対して `Err` ではなく `Ok("")` を返す。
/// 空値をそのまま採用すると `Authorization: Bearer ` (トークン部が空) を送ることになり、
/// GitHub は不正な資格情報として 401 を返す — ヘッダ自体を付けなければ未認証で成功して
/// いた取得が、空の env var を置いただけで全滅する。空値を「未設定」として読み飛ばし、
/// 後続の候補 (`GH_TOKEN`) へフォールバックさせる。
fn select_github_token(candidates: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    candidates
        .into_iter()
        .flatten()
        .find(|value| !value.trim().is_empty())
}

impl GitHubTagsAdapter {
    /// 新しい GitHub Tags アダプタを作成
    pub fn new(client: HttpClient) -> Self {
        // まず GITHUB_TOKEN を試し、次に GH_TOKEN を試す
        let token = select_github_token(
            ["GITHUB_TOKEN", "GH_TOKEN"]
                .into_iter()
                .map(|key| std::env::var(key).ok()),
        );

        Self {
            client,
            token,
            api_url: GITHUB_API_URL.to_string(),
            source_tags: Mutex::new(HashMap::new()),
        }
    }

    async fn list_tags<T: DeserializeOwned>(
        &self,
        package: &str,
        consumer: TagConsumer,
    ) -> Result<Vec<T>, RegistryError> {
        self.validate_package_name(package)?;
        let mut all = Vec::new();
        let mut url = self.build_url(package);
        let max_pages = match consumer {
            TagConsumer::Swift => 50,
            TagConsumer::Actions => 10,
        };

        for _ in 0..max_pages {
            let response = self.send(&url, package).await?;
            if let Some(error) = map_status_error(response.status(), package, self.registry_name())
            {
                return Err(error);
            }

            // 次ページ URL は body の消費前にヘッダから取り出しておく
            let next_url = response
                .headers()
                .get("link")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_next_link);

            let tags: Vec<T> =
                response
                    .json()
                    .await
                    .map_err(|e| RegistryError::InvalidResponse {
                        package: package.to_string(),
                        registry: self.registry_name().to_string(),
                        message: format!("failed to parse JSON: {}", e),
                    })?;

            all.extend(tags);

            match next_url {
                Some(next) if next.starts_with(&format!("{}/", self.api_url)) => url = next,
                Some(_) => {
                    return Err(
                        self.invalid_response(package, "unexpected GitHub pagination URL".into())
                    );
                }
                None => return Ok(all),
            }
        }

        // 最終ページにも次のリンクがあった。タグの並び順から版の新旧は判断できない。
        let message = format!(
            "GitHub tag list truncated at {max_pages} pages ({} tags); additional tags were not fetched",
            all.len()
        );
        match consumer {
            TagConsumer::Swift => Err(self.invalid_response(package, message)),
            TagConsumer::Actions => {
                eprintln!("⚠ {package}: {message}");
                Ok(all)
            }
        }
    }

    async fn annotated_date(
        &self,
        package: &str,
        tag: &str,
        expected_commit: Option<&str>,
    ) -> Result<Option<DateTime<Utc>>, RegistryError> {
        let Some(reference) = self
            .get_json::<GitHubReference>(
                &self.repo_url(package, &format!("git/ref/tags/{tag}")),
                package,
            )
            .await?
        else {
            return Ok(None);
        };
        if reference.object.kind != "tag" {
            return Ok(None);
        }
        if reference.object.sha.is_empty()
            || !reference.object.sha.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err(self.invalid_response(
                package,
                format!("unexpected tag object {:?}", reference.object.sha),
            ));
        }
        let object: Option<GitHubTagObject> = self
            .get_json(
                &self.repo_url(package, &format!("git/tags/{}", reference.object.sha)),
                package,
            )
            .await?;
        if let Some(expected) = expected_commit
            && !object
                .as_ref()
                .and_then(|tag| tag.object.as_ref())
                .is_some_and(|target| target.kind == "commit" && target.sha == expected)
        {
            return Ok(None);
        }
        object
            .and_then(|object| object.tagger)
            .map(|tagger| self.parse_date(package, &tagger.date))
            .transpose()
    }

    /// Actions はタグオブジェクトの ID ではなく、タグ一覧の commit.sha に固定する。
    pub(crate) async fn action_tags(
        &self,
        package: &str,
    ) -> Result<Vec<(String, String)>, RegistryError> {
        #[derive(Deserialize)]
        struct Tag {
            name: String,
            commit: Commit,
        }
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
        }
        self.list_tags::<Tag>(package, TagConsumer::Actions)
            .await?
            .into_iter()
            .map(|tag| {
                let sha = tag.commit.sha;
                if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(self.invalid_response(package, "expected a full commit SHA".into()));
                }
                Ok((tag.name, sha))
            })
            .collect()
    }

    /// 公開後にタグが移動した場合、古い公開日だけでは新しいコミットが通ってしまう。
    pub(crate) async fn action_eligible(
        &self,
        package: &str,
        tag: &str,
        sha: &str,
        cutoff: Option<DateTime<Utc>>,
    ) -> Result<bool, RegistryError> {
        #[derive(Deserialize)]
        struct Release {
            draft: bool,
            prerelease: bool,
            published_at: Option<DateTime<Utc>>,
        }
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
            committer: GitHubTagger,
        }

        let release = self
            .get_json::<Release>(
                &self.repo_url(package, &format!("releases/tags/{tag}")),
                package,
            )
            .await?;
        if release.as_ref().is_some_and(|r| r.draft || r.prerelease) {
            return Ok(false);
        }
        let Some(cutoff) = cutoff else {
            return Ok(true);
        };
        let published = match release {
            Some(release) => release.published_at,
            None => self.annotated_date(package, tag, Some(sha)).await?,
        };
        if !published.is_some_and(|date| date <= cutoff) {
            return Ok(false);
        }
        let commit = self
            .get_json::<Commit>(
                &self.repo_url(package, &format!("git/commits/{sha}")),
                package,
            )
            .await?
            .ok_or_else(|| self.invalid_response(package, "missing tag commit".into()))?;
        if commit.sha != sha {
            return Err(self.invalid_response(package, "unexpected tag commit".into()));
        }
        Ok(self.parse_date(package, &commit.committer.date)? <= cutoff)
    }

    #[cfg(test)]
    pub(crate) fn for_test(api_url: String) -> Self {
        Self {
            api_url,
            token: None,
            ..Self::new(HttpClient::new().unwrap())
        }
    }

    /// リポジトリ用のタグ URL を構築
    fn build_url(&self, owner_repo: &str) -> String {
        format!(
            "{}/repos/{}/tags?per_page={}",
            self.api_url, owner_repo, TAGS_PER_PAGE
        )
    }

    /// `owner/repo` (検証済み) の下の API の URL
    fn repo_url(&self, owner_repo: &str, path: &str) -> String {
        format!("{}/repos/{owner_repo}/{path}", self.api_url)
    }

    /// `version` に対して SPM が使うタグ (一覧を取得した後だけ分かる)
    fn source_tag(&self, package: &str, version: &str) -> Option<SourceTag> {
        self.source_tags
            .lock()
            .unwrap()
            .get(package)
            .and_then(|tags| tags.get(version))
            .cloned()
    }

    /// GitHub API へ 1 回問い合わせる。共通のリトライ経路 (429/5xx の再試行、
    /// Retry-After) を通し、GitHub が独自の意味で返す 401 / 403 だけをここでエラーにする。
    /// 404 などほかのステータスの扱いは呼び出し側が決める。
    async fn send(&self, url: &str, package: &str) -> Result<reqwest::Response, RegistryError> {
        self.send_as(url, package, "application/vnd.github+json")
            .await
    }

    pub(crate) async fn reachable(&self, repo: &str, sha: &str, head: &str) -> bool {
        let url = self.repo_url(repo, &format!("compare/{sha}...{head}?per_page=1"));
        matches!(self.get_json::<serde_json::Value>(&url,repo).await,Ok(Some(value)) if matches!(value["status"].as_str(),Some("identical"|"ahead")))
    }

    /// 検証済みのアクション名と完全な SHA だけを受け取る。巨大な定義を読み込まない。
    pub(crate) async fn action_definition(
        &self,
        action: &str,
        sha: &str,
    ) -> Result<Option<String>, RegistryError> {
        const LIMIT: usize = 256 * 1024;
        let mut parts = action.splitn(3, '/');
        let repo = format!(
            "{}/{}",
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default()
        );
        let path = parts
            .next()
            .map(|path| format!("{path}/"))
            .unwrap_or_default();
        for file in ["action.yml", "action.yaml"] {
            let url = self.repo_url(&repo, &format!("contents/{path}{file}?ref={sha}"));
            let mut response = self
                .send_as(&url, &repo, "application/vnd.github.raw+json")
                .await?;
            if response.status() == reqwest::StatusCode::NOT_FOUND {
                continue;
            }
            if let Some(error) = map_status_error(response.status(), &repo, self.registry_name()) {
                return Err(error);
            }
            let mut data = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| self.invalid_response(&repo, e.to_string()))?
            {
                if data.len() + chunk.len() > LIMIT {
                    return Err(
                        self.invalid_response(&repo, "action definition too large".to_string())
                    );
                }
                data.extend_from_slice(&chunk);
            }
            return String::from_utf8(data)
                .map(Some)
                .map_err(|e| self.invalid_response(&repo, e.to_string()));
        }
        Ok(None)
    }

    async fn send_as(
        &self,
        url: &str,
        package: &str,
        accept: &str,
    ) -> Result<reqwest::Response, RegistryError> {
        let response = self
            .client
            .get_response_with_retry(
                || {
                    let mut request = self.client.inner().get(url);
                    request = request.header("Accept", accept);
                    if let Some(ref token) = self.token {
                        request = request.header("Authorization", format!("Bearer {}", token));
                    }
                    request
                },
                package,
                self.registry_name(),
            )
            .await?;
        let status = response.status();
        if status == reqwest::StatusCode::FORBIDDEN {
            // GitHub はレート制限超過を 403 + X-RateLimit-Remaining: 0 で返す。
            // 認証エラーと区別して報告する (classify_forbidden を参照)。
            let remaining = response
                .headers()
                .get("x-ratelimit-remaining")
                .and_then(|v| v.to_str().ok());
            return Err(classify_forbidden(remaining));
        }
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(RegistryError::AuthenticationError {
                registry: self.registry_name().to_string(),
                message: format!("HTTP {}", status),
            });
        }
        Ok(response)
    }

    /// JSON を返す API を問い合わせる。404 (Release もタグも無い) なら `None`
    async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        package: &str,
    ) -> Result<Option<T>, RegistryError> {
        let response = self.send(url, package).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if let Some(error) = map_status_error(response.status(), package, self.registry_name()) {
            return Err(error);
        }
        response
            .json()
            .await
            .map(Some)
            .map_err(|e| self.invalid_response(package, format!("failed to parse JSON: {e}")))
    }

    /// Cargo Git では軽量タグと Release のないタグも扱う。注釈と Release が
    /// 両方存在すれば、コミットを含む 3 つの日時のうち最も新しいものを使う。
    pub(super) async fn git_date(
        &self,
        repo: &str,
        sha: &str,
        tag: Option<(&str, &str)>,
    ) -> Option<DateTime<Utc>> {
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
            commit: Details,
        }
        #[derive(Deserialize)]
        struct Details {
            committer: GitHubTagger,
        }
        self.validate_package_name(repo).ok()?;
        let commit = self
            .get_json::<Commit>(&self.repo_url(repo, &format!("commits/{sha}")), repo)
            .await
            .ok()??;
        if commit.sha.len() != 40
            || !commit.sha.starts_with(sha)
            || !commit.sha.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return None;
        }
        let mut latest = self.parse_date(repo, &commit.commit.committer.date).ok()?;
        if let Some((name, object)) = tag {
            if object != commit.sha {
                let annotation = self
                    .get_json::<GitHubTagObject>(
                        &self.repo_url(repo, &format!("git/tags/{object}")),
                        repo,
                    )
                    .await
                    .ok()??;
                let target = annotation.object?;
                if target.kind != "commit" || target.sha != commit.sha {
                    return None;
                }
                latest = latest.max(self.parse_date(repo, &annotation.tagger?.date).ok()?);
            }
            let mut url = reqwest::Url::parse(&self.repo_url(repo, "releases/tags")).ok()?;
            url.path_segments_mut().ok()?.push(name);
            if let Some(release) = self
                .get_json::<GitHubRelease>(url.as_str(), repo)
                .await
                .ok()?
            {
                latest = latest.max(self.parse_date(repo, &release.published_at?).ok()?);
            }
        }
        Some(latest)
    }

    /// 移転したリポジトリに旧所有者の許可を引き継がない。
    pub(crate) async fn current_owner(&self, repo: &str) -> Option<Vec<String>> {
        self.validate_package_name(repo).ok()?;
        let url = format!("{}/repos/{repo}", self.api_url);
        let response = self.send(&url, repo).await.ok()?;
        if !response.status().is_success() || response.url().as_str() != url {
            return None;
        }
        let data: serde_json::Value = response.json().await.ok()?;
        let login = data["owner"]["login"].as_str()?;
        if !data["full_name"].as_str()?.eq_ignore_ascii_case(repo)
            || !repo.split_once('/')?.0.eq_ignore_ascii_case(login)
        {
            return None;
        }
        Some(vec![login.to_string()])
    }

    fn invalid_response(&self, package: &str, message: String) -> RegistryError {
        RegistryError::InvalidResponse {
            package: package.to_string(),
            registry: self.registry_name().to_string(),
            message,
        }
    }

    fn parse_date(&self, package: &str, date: &str) -> Result<DateTime<Utc>, RegistryError> {
        DateTime::parse_from_rfc3339(date)
            .map(|date| date.with_timezone(&Utc))
            .map_err(|e| self.invalid_response(package, format!("invalid date {date:?}: {e}")))
    }

    /// パッケージ名が "owner/repo" 形式かつ GitHub の許容文字のみであることを検証する。
    /// owner/repo に `?` `#` `/` `..` 等が混ざると `build_url` で URL クエリ汚染や
    /// パストラバーサルが起きうるため、Maven Central と共通の検証
    /// (`is_valid_registry_id_segment`) で文字種を限定する。
    fn validate_package_name(&self, package: &str) -> Result<(), RegistryError> {
        let parts: Vec<&str> = package.split('/').collect();
        if parts.len() != 2
            || !is_valid_registry_id_segment(parts[0])
            || !is_valid_registry_id_segment(parts[1])
        {
            return Err(RegistryError::InvalidPackageName {
                name: package.to_string(),
                registry: self.registry_name().to_string(),
                reason: "expected format: owner/repo with [A-Za-z0-9._-] characters".to_string(),
            });
        }
        Ok(())
    }
}

/// `Link` ヘッダから `rel="next"` の URL を取り出す
///
/// GitHub のページネーション形式:
/// URL 例: `<https://api.github.com/...?page=2>; rel="next", <https://api.github.com/...?page=5>; rel="last"`
fn parse_next_link(link_header: &str) -> Option<String> {
    for part in link_header.split(',') {
        let part = part.trim();
        let mut sections = part.split(';');
        let url_section = sections.next()?.trim();
        if !(url_section.starts_with('<') && url_section.ends_with('>')) {
            continue;
        }
        let url = &url_section[1..url_section.len() - 1];
        for param in sections {
            let param = param.trim();
            if param == r#"rel="next""# || param == "rel=next" {
                return Some(url.to_string());
            }
        }
    }
    None
}

/// 403 Forbidden レスポンスをレート制限か認証エラーかに分類する
///
/// GitHub は未認証クライアントのレート制限超過を (429 ではなく)
/// 403 + `X-RateLimit-Remaining: 0` で返すため、このヘッダで分類する。
/// レート制限の場合は GITHUB_TOKEN / GH_TOKEN の設定を促すヒントを含める。
/// それ以外の 403 (SAML 強制、IP 制限等) は従来どおり認証エラーとして扱う。
fn classify_forbidden(rate_limit_remaining: Option<&str>) -> RegistryError {
    if rate_limit_remaining.is_some_and(|v| v.trim() == "0") {
        RegistryError::RateLimitExceeded {
            registry: "GitHub Tags (set GITHUB_TOKEN or GH_TOKEN to increase the API rate limit)"
                .to_string(),
        }
    } else {
        RegistryError::AuthenticationError {
            registry: "GitHub Tags".to_string(),
            message: "HTTP 403 Forbidden".to_string(),
        }
    }
}

#[async_trait]
impl RegistryAdapter for GitHubTagsAdapter {
    fn language(&self) -> Language {
        Language::Swift
    }

    fn registry_name(&self) -> &'static str {
        "GitHub Tags"
    }

    async fn fetch_versions(&self, package: &str) -> Result<Vec<VersionInfo>, RegistryError> {
        let mut versions = Vec::new();
        let mut tags_by_version = HashMap::new();
        let tags = self
            .list_tags::<GitHubTag>(package, TagConsumer::Swift)
            .await?;
        collect_tag_versions(
            tags.into_iter().map(|tag| tag.name),
            &mut tags_by_version,
            &mut versions,
        );

        // バージョンでソート
        versions.sort();
        self.source_tags
            .lock()
            .unwrap()
            .insert(package.to_string(), tags_by_version);

        Ok(versions)
    }

    /// `version` に SPM が使うタグの公開日。Release の `published_at` を使い、Release の
    /// 無い注釈付きタグはタグを作った日時 (`tagger.date`) で代える。別名のタグの Release は
    /// 使わない (指すコミットが違いうる)。SPM がどのタグを使うか決まらない版も公開日不明
    /// (`None`) にする。Release の `created_at` は元のコミットの日時なので使わない。
    /// 軽量タグはコミットを直接指し、コミットの日時はタグを打った日より古いことがあるので
    /// 公開日不明にする。通信やレート制限の失敗は不明にせずエラーにする。
    async fn fetch_release_date(
        &self,
        package: &str,
        version: &str,
    ) -> Result<Option<DateTime<Utc>>, RegistryError> {
        self.validate_package_name(package)?;
        let tag = match self.source_tag(package, version) {
            Some(tag) => tag,
            // 一覧を別のアダプタが取得していた (共有キャッシュ) ので、タグ名を知らない
            None => {
                self.fetch_versions(package).await?;
                self.source_tag(package, version).ok_or_else(|| {
                    self.invalid_response(package, format!("no tag for version {version}"))
                })?
            }
        };
        if tag.ambiguous {
            return Ok(None);
        }
        let tag = tag.name;
        // タグ名は SPM の版として読めたもの (英数字・`.`・`-`・`+`) だけ。パスに置くと `+` の
        // 解釈が揺れるので符号化する
        if !tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        {
            return Err(self.invalid_response(package, format!("unexpected tag name {tag:?}")));
        }
        let tag = tag.replace('+', "%2B");
        let release: Option<GitHubRelease> = self
            .get_json(
                &self.repo_url(package, &format!("releases/tags/{tag}")),
                package,
            )
            .await?;
        if let Some(published_at) = release.and_then(|release| release.published_at) {
            return self.parse_date(package, &published_at).map(Some);
        }
        self.annotated_date(package, &tag, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_github_tags_adapter_language() {
        let client = HttpClient::new().unwrap();
        let adapter = GitHubTagsAdapter::new(client);
        assert_eq!(adapter.language(), Language::Swift);
    }

    #[test]
    fn test_github_tags_adapter_registry_name() {
        let client = HttpClient::new().unwrap();
        let adapter = GitHubTagsAdapter::new(client);
        assert_eq!(adapter.registry_name(), "GitHub Tags");
    }

    #[test]
    fn test_build_url() {
        let client = HttpClient::new().unwrap();
        let adapter = GitHubTagsAdapter::new(client);
        assert_eq!(
            adapter.build_url("apple/swift-argument-parser"),
            "https://api.github.com/repos/apple/swift-argument-parser/tags?per_page=100"
        );
    }

    #[test]
    fn test_validate_package_name_valid() {
        let client = HttpClient::new().unwrap();
        let adapter = GitHubTagsAdapter::new(client);
        assert!(adapter.validate_package_name("apple/swift-nio").is_ok());
    }

    #[test]
    fn test_validate_package_name_invalid_no_slash() {
        let client = HttpClient::new().unwrap();
        let adapter = GitHubTagsAdapter::new(client);
        assert!(adapter.validate_package_name("swift-nio").is_err());
    }

    #[test]
    fn test_validate_package_name_invalid_empty_parts() {
        let client = HttpClient::new().unwrap();
        let adapter = GitHubTagsAdapter::new(client);
        assert!(adapter.validate_package_name("/swift-nio").is_err());
        assert!(adapter.validate_package_name("apple/").is_err());
    }

    #[test]
    fn test_extract_semver_tag_matches() {
        // 安定版タグ
        assert!(extract_semver_tag("1.0.0").is_some());
        assert!(extract_semver_tag("v1.0.0").is_some());
        assert!(extract_semver_tag("V1.0.0").is_some());
        assert!(extract_semver_tag("v10.20.30").is_some());
        // SPM は semver 2.0.0 準拠なのでプレリリース/ビルドメタデータ付きタグも取得対象に含める
        // (安定版/プレリリースの選別は UpdateJudge::stable_candidates に委ねる)
        assert!(extract_semver_tag("1.0.0-beta.1").is_some());
        assert!(extract_semver_tag("v1.0.0-rc.1").is_some());
        assert!(extract_semver_tag("V1.0.0-rc.1+sha.abc").is_some());
        assert!(extract_semver_tag("1.0.0+build.123").is_some());
        // SPM の `Version(tag:)` は 2 セグメントのコアを patch=0 として受理する
        assert!(extract_semver_tag("1.0").is_some());
        assert!(extract_semver_tag("v1.0").is_some());
        // 不正な形式は弾く
        assert!(extract_semver_tag("not-a-version").is_none());
        assert!(extract_semver_tag("1.0.0-").is_none()); // 末尾ハイフンのみは不可
        assert!(extract_semver_tag("1.0.0+").is_none()); // 末尾プラスのみは不可
        assert!(extract_semver_tag("1.0.0-alpha..1").is_none()); // 空の識別子は不可
    }

    #[test]
    fn test_extract_semver_tag_extracts_version() {
        assert_eq!(extract_semver_tag("v1.2.3").as_deref(), Some("1.2.3"));
        assert_eq!(extract_semver_tag("V1.2.3").as_deref(), Some("1.2.3"));
        assert_eq!(extract_semver_tag("1.2.3").as_deref(), Some("1.2.3"));

        // プレリリース/ビルドメタデータも含めて返す ('v' プレフィックスのみ除去)
        assert_eq!(
            extract_semver_tag("v1.2.3-beta.1").as_deref(),
            Some("1.2.3-beta.1")
        );
        assert_eq!(
            extract_semver_tag("1.2.3-rc.1+sha.abc").as_deref(),
            Some("1.2.3-rc.1+sha.abc")
        );
    }

    /// バグ回帰テスト: 2 セグメントのタグ (`v2.5` / `0.6` / `1.2`) を候補に載せる。
    ///
    /// SwiftPM の `Version(tag:)` は `usesLenientParsing: true` なので、これらのタグは
    /// `2.5.0` / `0.6.0` / `1.2.0` として解決できる (`ReactiveCocoa` / `Moya` /
    /// `PromiseKit` が実際にこの形のタグを使っている)。以前は取得側で無言で落としており、
    /// 候補が空のまま `AlreadyLatest` と判定されて更新を取りこぼしていた。
    #[test]
    fn test_extract_semver_tag_normalizes_two_segment_tags() {
        assert_eq!(extract_semver_tag("1.2").as_deref(), Some("1.2.0"));
        assert_eq!(extract_semver_tag("v2.5").as_deref(), Some("2.5.0"));
        assert_eq!(extract_semver_tag("V0.6").as_deref(), Some("0.6.0"));
        assert_eq!(extract_semver_tag("0.0").as_deref(), Some("0.0.0"));
        // プレリリース / ビルドメタデータはコアの後ろへそのまま繋ぎ直す
        assert_eq!(
            extract_semver_tag("v2.5-beta.1").as_deref(),
            Some("2.5.0-beta.1")
        );
        assert_eq!(
            extract_semver_tag("1.2+build.5").as_deref(),
            Some("1.2.0+build.5")
        );
        assert_eq!(
            extract_semver_tag("v1.2-rc.1+sha.abc").as_deref(),
            Some("1.2.0-rc.1+sha.abc")
        );
    }

    /// 2 セグメント補完は既存の受理規則 (先頭ゼロ・セグメント数・空識別子) を緩めない
    #[test]
    fn test_extract_semver_tag_two_segment_keeps_existing_rules() {
        // 1 セグメント / 4 セグメントは対象外
        assert!(extract_semver_tag("1").is_none());
        assert!(extract_semver_tag("v1").is_none());
        assert!(extract_semver_tag("1.2.3.4").is_none());
        // 補完後も先頭ゼロは invalid
        assert!(extract_semver_tag("1.02").is_none());
        assert!(extract_semver_tag("01.2").is_none());
        // CalVer の 2 セグメント (`2024.01`) も先頭ゼロで弾かれる
        assert!(extract_semver_tag("2024.01").is_none());
        // 数値でないコアは補完しても invalid
        assert!(extract_semver_tag("release-1.2").is_none());
        assert!(extract_semver_tag("1.x").is_none());
        // 空の識別子・末尾の区切りは従来どおり不可
        assert!(extract_semver_tag("1.2-").is_none());
        assert!(extract_semver_tag("1.2+").is_none());
        assert!(extract_semver_tag("1.2-alpha..1").is_none());
        // 空白付きは従来どおり不可
        assert!(extract_semver_tag("v1.2 ").is_none());
    }

    #[test]
    fn test_normalize_lenient_two_segment_core() {
        assert_eq!(
            normalize_lenient_two_segment_core("1.2"),
            Some("1.2.0".to_string())
        );
        assert_eq!(
            normalize_lenient_two_segment_core("1.2-rc.1"),
            Some("1.2.0-rc.1".to_string())
        );
        // コアが 2 セグメントでなければ対象外
        assert_eq!(normalize_lenient_two_segment_core("1.2.3"), None);
        assert_eq!(normalize_lenient_two_segment_core("1"), None);
        assert_eq!(normalize_lenient_two_segment_core(""), None);
        assert_eq!(normalize_lenient_two_segment_core("-beta"), None);
    }

    /// バグ回帰テスト: 先頭ゼロを含むタグは候補にしない。
    ///
    /// SPM の `Version` は semver 2.0.0 の厳格パースなので `2024.01.15` のような
    /// CalVer タグを `Package.swift` に書き込むと `swift build` が
    /// `Invalid semantic version string` で manifest ごと読み込みに失敗する。しかも
    /// `2024 > 1` なので通常の semver タグと混在するリポジトリでは必ず最新として
    /// 選ばれてしまう。以前は取得側の正規表現だけが先頭ゼロを許していた。
    #[test]
    fn test_extract_semver_tag_rejects_leading_zeros() {
        assert!(extract_semver_tag("2024.01.15").is_none());
        assert!(extract_semver_tag("v2024.01.15").is_none());
        assert!(extract_semver_tag("1.02.0").is_none());
        assert!(extract_semver_tag("1.2.03").is_none());
        assert!(extract_semver_tag("01.2.3").is_none());
        // プレリリースの数値識別子も先頭ゼロは invalid (semver 2.0.0)
        assert!(extract_semver_tag("1.2.3-01").is_none());
    }

    /// 取得側 (GitHub Tags) が返す値は必ずマニフェスト側 (`Package.swift`) で書ける形に
    /// なっていること。二重管理していた正規表現を `SwiftVersionParser` へ委譲した回帰テスト。
    ///
    /// 受理**範囲**は SPM に合わせて取得側の方が広い (2 セグメントのタグを patch=0 として
    /// 受理する) が、返す**値**は常に 3 セグメントへ正規化済みでなければならない。
    /// ここが崩れると judge が選んだ候補を writer が書き戻せず report/apply が矛盾する。
    #[test]
    fn test_extract_semver_tag_output_is_writable_by_manifest_parser() {
        for tag in [
            "1.2.3",
            "v1.2.3",
            "2024.01.15",
            "1.02.0",
            "1.2.03",
            "1.0.0-beta.1",
            "1.0.0+build.123",
            "1.0.0-rc.1+sha.abc",
            "1.2.3-01",
            "1.0",
            "v2.5",
            "1.2-rc.1",
            "1.2+build.5",
            "1.02",
            "not-a-version",
        ] {
            let Some(extracted) = extract_semver_tag(tag) else {
                continue;
            };
            assert!(
                SwiftVersionParser.parse(&extracted).is_some(),
                "tag {} produced {} which SwiftVersionParser rejects",
                tag,
                extracted
            );
        }

        // 3 セグメントのタグは正規化を挟まずそのまま通す (既存挙動)
        for tag in ["1.2.3", "v1.2.3", "1.0.0-rc.1+sha.abc"] {
            let body = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
            assert_eq!(extract_semver_tag(tag).as_deref(), Some(body));
        }
    }

    #[test]
    fn test_extract_semver_tag_rejects_whitespace() {
        // タグ名に空白が混ざる形は受理しない (パーサ側の trim に引きずられない)
        assert!(extract_semver_tag(" 1.2.3").is_none());
        assert!(extract_semver_tag("1.2.3 ").is_none());
    }

    /// バグ回帰テスト: `1.2` と `1.2.0` が同居するリポジトリで候補を重複させない。
    /// SPM も同じ `Version` に解決されるタグを 1 つに束ねている。
    #[test]
    fn test_collect_tag_versions_dedupes_normalized_tags() {
        let mut tags = HashMap::new();
        let mut versions = Vec::new();
        collect_tag_versions(
            ["v1.2", "1.2.0", "1.2", "v2.5", "not-a-version", "2.5.0"]
                .into_iter()
                .map(str::to_string),
            &mut tags,
            &mut versions,
        );
        let names: Vec<&str> = versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(names, vec!["1.2.0", "2.5.0"]);
        // 公開日は SPM が使うタグ (区切りの多い方、同じなら `v` の無い方) で問い合わせる
        assert_eq!(tags["1.2.0"].name, "1.2.0");
        assert_eq!(tags["2.5.0"].name, "2.5.0");
        assert!(!tags["1.2.0"].ambiguous && !tags["2.5.0"].ambiguous);
    }

    /// ページをまたいで同じバージョンが現れても重複せず、どのページの順でも同じタグを選ぶ
    #[test]
    fn test_collect_tag_versions_dedupes_across_pages() {
        for pages in [
            [vec!["1.2"], vec!["v1.2.0", "1.3"]],
            [vec!["v1.2.0", "1.3"], vec!["1.2"]],
        ] {
            let mut tags = HashMap::new();
            let mut versions = Vec::new();
            for page in pages {
                collect_tag_versions(
                    page.into_iter().map(str::to_string),
                    &mut tags,
                    &mut versions,
                );
            }
            let mut names: Vec<&str> = versions.iter().map(|v| v.version.as_str()).collect();
            names.sort();
            assert_eq!(names, vec!["1.2.0", "1.3.0"]);
            assert_eq!(tags["1.2.0"].name, "v1.2.0");
        }
    }

    /// SPM の順位が同じタグの組 (`1.2.0` と `V1.2.0`) は、SPM がどちらを使うか決まらない。
    /// 順位の高いタグが加わると決まる。
    #[test]
    fn tags_of_equal_spm_rank_are_ambiguous() {
        let collect = |names: &[&str]| {
            let mut tags = HashMap::new();
            collect_tag_versions(
                names.iter().map(|name| name.to_string()),
                &mut tags,
                &mut Vec::new(),
            );
            tags.remove("1.2.0").unwrap()
        };
        for (names, expected, ambiguous) in [
            (&["1.2", "v1.2.0"][..], "v1.2.0", false),
            (&["v1.2.0", "1.2.0"][..], "1.2.0", false),
            (&["v1.2.0", "V1.2.0"][..], "V1.2.0", false),
            (&["1.2.0", "V1.2.0"][..], "1.2.0", true),
            (&["V1.2", "1.2", "v1.2.0"][..], "v1.2.0", false),
        ] {
            let tag = collect(names);
            assert_eq!(
                (tag.name.as_str(), tag.ambiguous),
                (expected, ambiguous),
                "{names:?}"
            );
        }
    }

    fn local_adapter(api_url: String) -> GitHubTagsAdapter {
        GitHubTagsAdapter::for_test(api_url)
    }

    const JSON: &str = "200 OK\r\nContent-Type: application/json\r\n";

    /// Issue #59: タグの一覧に公開日は無い。Release があればその公開日を使い、無ければ
    /// 注釈付きタグの日時で代える。軽量タグと公開前の Release は公開日不明にする。
    #[tokio::test]
    async fn release_dates_come_from_releases_then_annotated_tags() {
        let (api, handle) = crate::test_support::http::serve_responses(vec![
            (
                "GET /repos/o/r/tags?per_page=100 ",
                JSON,
                r#"[{"name":"v1.0.0"},{"name":"1.1.0"},{"name":"1.2.0"},{"name":"1.3.0+build.1"}]"#,
            ),
            (
                "GET /repos/o/r/releases/tags/v1.0.0 ",
                JSON,
                r#"{"tag_name":"v1.0.0","published_at":"2026-10-20T16:31:06Z","created_at":"2026-01-01T00:00:00Z"}"#,
            ),
            (
                "GET /repos/o/r/releases/tags/1.1.0 ",
                "404 Not Found\r\n",
                r#"{"message":"Not Found"}"#,
            ),
            (
                "GET /repos/o/r/git/ref/tags/1.1.0 ",
                JSON,
                r#"{"ref":"refs/tags/1.1.0","object":{"type":"tag","sha":"0123abcd"}}"#,
            ),
            (
                "GET /repos/o/r/git/tags/0123abcd ",
                JSON,
                r#"{"tagger":{"name":"example","date":"2026-09-01T00:00:00Z"}}"#,
            ),
            (
                "GET /repos/o/r/releases/tags/1.2.0 ",
                JSON,
                r#"{"published_at":null}"#,
            ),
            (
                "GET /repos/o/r/git/ref/tags/1.2.0 ",
                JSON,
                r#"{"object":{"type":"commit","sha":"89ab"}}"#,
            ),
            // `+` はパスで揺れなく読まれるよう符号化する
            (
                "GET /repos/o/r/releases/tags/1.3.0%2Bbuild.1 ",
                JSON,
                r#"{"published_at":"2026-10-01T00:00:00Z"}"#,
            ),
        ]);
        let adapter = local_adapter(api);
        adapter.fetch_versions("o/r").await.unwrap();
        let date = |version: &'static str| adapter.fetch_release_date("o/r", version);
        assert_eq!(
            date("1.0.0").await.unwrap().unwrap().to_rfc3339(),
            "2026-10-20T16:31:06+00:00"
        );
        assert_eq!(
            date("1.1.0").await.unwrap().unwrap().to_rfc3339(),
            "2026-09-01T00:00:00+00:00"
        );
        assert_eq!(date("1.2.0").await.unwrap(), None);
        assert_eq!(
            date("1.3.0+build.1").await.unwrap().unwrap().to_rfc3339(),
            "2026-10-01T00:00:00+00:00"
        );
        handle.join().unwrap();
    }

    /// レート制限や壊れた応答は公開日不明にせず、エラーにする。一覧を別のアダプタが
    /// 取得していた (共有キャッシュ) 場合は、タグ名を知るために一覧を取り直す。
    #[tokio::test]
    async fn release_date_failures_are_errors_not_unknown_dates() {
        let (api, handle) = crate::test_support::http::serve_responses(vec![
            (
                "GET /repos/o/r/tags?per_page=100 ",
                JSON,
                r#"[{"name":"1.0.0"},{"name":"1.1.0"}]"#,
            ),
            (
                "GET /repos/o/r/releases/tags/1.0.0 ",
                "403 Forbidden\r\nX-RateLimit-Remaining: 0\r\n",
                r#"{"message":"API rate limit exceeded"}"#,
            ),
            (
                "GET /repos/o/r/releases/tags/1.1.0 ",
                JSON,
                r#"{"published_at":"yesterday"}"#,
            ),
        ]);
        let adapter = local_adapter(api);
        let error = adapter
            .fetch_release_date("o/r", "1.0.0")
            .await
            .unwrap_err();
        assert!(
            matches!(error, RegistryError::RateLimitExceeded { .. }),
            "{error:?}"
        );
        let error = adapter
            .fetch_release_date("o/r", "1.1.0")
            .await
            .unwrap_err();
        assert!(
            matches!(error, RegistryError::InvalidResponse { .. }),
            "{error:?}"
        );
        handle.join().unwrap();
    }

    /// SPM がどのタグを使うか決まらない版は、公開日を問い合わせずに不明とする
    #[tokio::test]
    async fn ambiguous_tags_have_no_release_date() {
        let (api, handle) = crate::test_support::http::serve_responses(vec![(
            "GET /repos/o/r/tags?per_page=100 ",
            JSON,
            r#"[{"name":"1.2.0"},{"name":"V1.2.0"}]"#,
        )]);
        let adapter = local_adapter(api);
        assert_eq!(
            adapter.fetch_release_date("o/r", "1.2.0").await.unwrap(),
            None
        );
        handle.join().unwrap();
    }

    #[test]
    fn test_deserialize_github_tag() {
        let json = r#"{"name": "1.0.0", "zipball_url": "...", "tarball_url": "...", "commit": {"sha": "abc", "url": "..."}}"#;
        let tag: GitHubTag = serde_json::from_str(json).unwrap();
        assert_eq!(tag.name, "1.0.0");
    }

    /// バグ回帰テスト: `Link` ヘッダの rel="next" を正しく取り出せる。
    /// 以前はページネーション未対応で、100 タグ超のリポジトリ
    /// (タグが新しい順とは限らない) で取得漏れが起きていた。
    #[test]
    fn test_parse_next_link_github_format() {
        let header = r#"<https://api.github.com/repositories/123/tags?per_page=100&page=2>; rel="next", <https://api.github.com/repositories/123/tags?per_page=100&page=5>; rel="last""#;
        assert_eq!(
            parse_next_link(header),
            Some("https://api.github.com/repositories/123/tags?per_page=100&page=2".to_string())
        );
    }

    #[test]
    fn test_parse_next_link_last_page_has_no_next() {
        // 最終ページの Link ヘッダには rel="next" が含まれない
        let header = r#"<https://api.github.com/repositories/123/tags?per_page=100&page=4>; rel="prev", <https://api.github.com/repositories/123/tags?per_page=100&page=1>; rel="first""#;
        assert_eq!(parse_next_link(header), None);
    }

    #[test]
    fn test_parse_next_link_next_not_first_entry() {
        // rel="next" が先頭以外に来ても取り出せる
        let header =
            r#"<https://example.com/p1>; rel="prev", <https://example.com/p3>; rel="next""#;
        assert_eq!(
            parse_next_link(header),
            Some("https://example.com/p3".to_string())
        );
    }

    #[test]
    fn test_parse_next_link_unquoted_rel() {
        // RFC 8288 上は rel=next (引用符なし) も有効
        let header = "<https://example.com/p2>; rel=next";
        assert_eq!(
            parse_next_link(header),
            Some("https://example.com/p2".to_string())
        );
    }

    #[test]
    fn test_parse_next_link_malformed_header() {
        assert_eq!(parse_next_link(""), None);
        assert_eq!(parse_next_link("garbage"), None);
        assert_eq!(
            parse_next_link(r#"https://example.com/p2; rel="next""#),
            None
        ); // <> なし
    }

    /// バグ回帰テスト: 403 + X-RateLimit-Remaining: 0 はレート制限として分類され、
    /// GITHUB_TOKEN の設定を促すヒントを含む。以前は全ての 403 を認証エラーとして
    /// 報告していたため、未認証クライアントのレート制限超過が原因と分からなかった。
    #[test]
    fn test_classify_forbidden_rate_limited() {
        let err = classify_forbidden(Some("0"));
        match &err {
            RegistryError::RateLimitExceeded { registry } => {
                assert!(registry.contains("GITHUB_TOKEN"));
                assert!(registry.contains("GH_TOKEN"));
            }
            other => panic!("expected RateLimitExceeded, got: {:?}", other),
        }
        // 空白付きヘッダ値も許容する
        assert!(matches!(
            classify_forbidden(Some(" 0 ")),
            RegistryError::RateLimitExceeded { .. }
        ));
    }

    #[test]
    fn test_classify_forbidden_auth_error() {
        // X-RateLimit-Remaining ヘッダなし → 従来どおり認証エラー
        assert!(matches!(
            classify_forbidden(None),
            RegistryError::AuthenticationError { .. }
        ));
        // remaining が 0 以外 (= レート制限ではない 403: SAML 強制や IP 制限等)
        assert!(matches!(
            classify_forbidden(Some("42")),
            RegistryError::AuthenticationError { .. }
        ));
    }

    // Link にローカルサーバの動的なポート番号を含める。最終ページで初めて
    // SwiftPM の読めるタグが現れ、more のときはさらに次のページを指す。
    fn tag_pages(last: usize, more: bool) -> (GitHubTagsAdapter, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let adapter = local_adapter(api.clone());
        let handle = std::thread::spawn(move || {
            let mut path = "/repos/o/r/tags?per_page=100".to_string();
            for page in 1..=last {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(&stream).lines();
                let request = lines.next().unwrap().unwrap();
                assert_eq!(request.split_whitespace().nth(1), Some(path.as_str()));
                for line in lines {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                let tags = (0..100)
                    .map(|index| {
                        let name = match (page == last, index) {
                            (true, 0) => "600.0.0".to_string(),
                            (true, 1) => "v604.0.0".to_string(),
                            _ => format!("swift-SNAPSHOT-{page}-{index}"),
                        };
                        serde_json::json!({"name": name, "commit": {"sha": "a".repeat(40)}})
                    })
                    .collect::<Vec<_>>();
                let body = serde_json::to_string(&tags).unwrap();
                path = format!("/repos/o/r/tags?per_page=100&page={}", page + 1);
                let link = if page < last || more {
                    format!("Link: <{api}{path}>; rel=\"next\"\r\n")
                } else {
                    String::new()
                };
                write!(
                    stream,
                    "HTTP/1.1 {JSON}{link}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (adapter, handle)
    }

    #[tokio::test]
    async fn swift_finds_releases_after_one_thousand_snapshot_tags() {
        let (adapter, handle) = tag_pages(11, false);
        let versions = adapter.fetch_versions("o/r").await.unwrap();
        let names: Vec<_> = versions.iter().map(|v| v.version.as_str()).collect();
        assert_eq!(names, ["600.0.0", "604.0.0"]);
        assert_eq!(
            adapter.source_tag("o/r", "604.0.0").unwrap().name,
            "v604.0.0"
        );
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn swift_requires_a_complete_tag_list_at_the_page_limit() {
        for more in [false, true] {
            let (adapter, handle) = tag_pages(50, more);
            let result = adapter.fetch_versions("o/r").await;
            if more {
                let error = result.unwrap_err().to_string();
                assert!(
                    error.contains("GitHub tag list truncated at 50 pages (5000 tags)"),
                    "{error}"
                );
                assert!(adapter.source_tag("o/r", "604.0.0").is_none());
            } else {
                assert_eq!(result.unwrap().len(), 2);
            }
            handle.join().unwrap();
        }
    }

    #[tokio::test]
    async fn actions_keep_the_first_ten_pages_when_more_tags_exist() {
        let (adapter, handle) = tag_pages(10, true);
        let tags = adapter.action_tags("o/r").await.unwrap();
        assert_eq!(tags.len(), 1000);
        handle.join().unwrap();
    }

    /// GitHub Tags API が返さない公開日を実在する日時として扱わない。
    #[test]
    fn test_version_info_has_unknown_release_date() {
        let info = VersionInfo::undated("1.2.3");
        assert_eq!(info.released_at, None);
    }
}
