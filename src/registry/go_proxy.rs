//! Go Module Proxy アダプタ
//!
//! Go Module Proxy からモジュールバージョン情報を取得する。
//! API エンドポイント:
//! - バージョン一覧: https://proxy.golang.org/{module}/@v/list
//! - バージョン情報: https://proxy.golang.org/{module}/@v/{version}.info
//! - go.mod: https://proxy.golang.org/{module}/@v/{version}.mod
//!
//! `@v/list` は Go 本体が候補として採用しない版も含むため、そのまま使わずに
//! `+incompatible` の選別 (`filter_incompatible_versions`) と retract の除外を
//! 適用してから候補にする。

use crate::domain::Language;
use crate::error::RegistryError;
use crate::manifest::GoModParser;
use crate::registry::{HttpClient, RegistryAdapter};
use crate::update::{VersionInfo, compare_semver_versions};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::header::LAST_MODIFIED;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Mutex;

/// Go Module Proxy のベース URL
const GO_PROXY_URL: &str = "https://proxy.golang.org";

/// Go Module Proxy アダプタ
pub struct GoProxyAdapter {
    client: HttpClient,
    /// proxy の起点の URL (テストではローカルのサーバー)
    base_url: String,
    /// retract と +incompatible のために読んだ .mod の URL と Last-Modified。
    /// 最新版が更新候補になったときに同じファイルを取り直さない。
    mod_dates: Mutex<HashMap<String, Option<DateTime<Utc>>>>,
}

/// バージョン情報レスポンス
#[derive(Debug, Deserialize)]
struct VersionInfoResponse {
    /// バージョン文字列
    #[serde(rename = "Version")]
    version: String,
    /// バージョンが作成された時刻
    #[serde(rename = "Time")]
    time: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Retraction {
    Exact(String),
    Range { lower: String, upper: String },
}

impl GoProxyAdapter {
    /// 新しい Go Proxy アダプタを作成
    pub fn new(client: HttpClient) -> Self {
        Self {
            client,
            base_url: GO_PROXY_URL.to_string(),
            mod_dates: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_base_url(client: HttpClient, base_url: &str) -> Self {
        Self {
            base_url: base_url.to_string(),
            ..Self::new(client)
        }
    }

    async fn fetch_go_mod(&self, module: &str, version: &str) -> Result<String, RegistryError> {
        let url = self.build_mod_url(module, version);
        let response = self
            .client
            .get_with_context(&url, module, self.registry_name())
            .await?;
        let modified = last_modified(&response);
        let content = response
            .text()
            .await
            .map_err(|error| RegistryError::InvalidResponse {
                package: module.to_string(),
                registry: self.registry_name().to_string(),
                message: format!("failed to read go.mod for {version}: {error}"),
            })?;
        self.mod_dates.lock().unwrap().insert(url, modified);
        Ok(content)
    }

    /// バージョン一覧用の URL を構築
    fn build_list_url(&self, module: &str) -> String {
        // モジュールパスを URL エンコード (大文字小文字を区別しない検索のため)
        let encoded_module = self.module_url(module);
        format!("{}/@v/list", encoded_module)
    }

    /// バージョン情報用の URL を構築
    ///
    /// Go Module Proxy プロトコルは `$module` と `$version` の両方を case-encode するため
    /// (https://go.dev/ref/mod#goproxy-protocol)、バージョンにも適用する。
    /// 適用しないと `v1.0.0-RC1` のような大文字入りバージョンの `.info` 取得が
    /// 404 になり、そのバージョンが候補から silent に欠落する。
    fn build_info_url(&self, module: &str, version: &str) -> String {
        let encoded_module = self.module_url(module);
        format!("{}/@v/{}.info", encoded_module, Self::case_encode(version))
    }

    /// 指定バージョンの `go.mod` 取得 URL を構築する。
    fn build_mod_url(&self, module: &str, version: &str) -> String {
        let encoded_module = self.module_url(module);
        format!("{}/@v/{}.mod", encoded_module, Self::case_encode(version))
    }

    /// タグ付きバージョンがないモジュール向けの `@latest` URL を構築する。
    fn build_latest_url(&self, module: &str) -> String {
        format!("{}/@latest", self.module_url(module))
    }

    /// モジュールの URL (モジュールパスは case-encode する)
    fn module_url(&self, module: &str) -> String {
        format!("{}/{}", self.base_url, Self::case_encode(module))
    }

    /// Go Module Proxy プロトコルの case-encoding (ASCII 大文字 → `!` + 小文字)
    ///
    /// 大文字小文字を区別しないファイルシステム上での曖昧さを避けるためのエンコードで、
    /// モジュールパスとバージョン文字列の両方に適用される。
    /// Go の仕様では ASCII 大文字のみが対象なので `is_ascii_uppercase` で判定する
    /// (Unicode 大文字まで変換すると仕様外のエンコードになる)。
    fn case_encode(s: &str) -> String {
        let mut encoded = String::with_capacity(s.len());

        for ch in s.chars() {
            if ch.is_ascii_uppercase() {
                encoded.push('!');
                encoded.push(ch.to_ascii_lowercase());
            } else {
                encoded.push(ch);
            }
        }

        encoded
    }
}

/// Go の `semver.Prerelease(v) != ""` と同じ規則でプレリリースか判定する。
///
/// Go 本体 (`modload.filterVersions`) はプレリリースかどうかを
/// `semver.Prerelease(v) != ""`、つまり **build metadata を除いた版に `-` 以降が
/// あるか**だけで決める。汎用の `is_prerelease_version` は `alpha` / `rc` 等の
/// 識別子を語として探すヒューリスティックなので、`v1.2.3-1` のような純数値
/// prerelease を release と誤判定し、Go 本体と違う版の `go.mod` を retract の
/// 情報源にしてしまう。
///
/// 判定内容は `update::version_info::is_semver_prerelease_version` と同じだが、
/// あちらは private モジュール内の `pub(crate)` 関数で `crate::update` から
/// 再エクスポートされておらず、レジストリ層からは参照できないため同じ規則を
/// ここへ置く (`+incompatible` は build metadata なので release 扱いになる)。
fn is_go_prerelease_version(version: &str) -> bool {
    let public = version.split('+').next().unwrap_or(version);
    public
        .split_once('-')
        .is_some_and(|(_, prerelease)| !prerelease.is_empty())
}

/// プロキシのバージョン一覧から、retract 情報を保持する生の最新バージョンを選ぶ。
///
/// Go の `@latest` と同じく、安定版が1件でもあれば最上位の安定版を選び、
/// 安定版がなければ最上位のプレリリースを選ぶ。retract 適用前の一覧を使うため、
/// 最新版が自身を retract している場合も、その `go.mod` を情報源にできる。
fn latest_version_for_retractions<'a>(
    versions: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let mut latest_release: Option<&str> = None;
    let mut latest_prerelease: Option<&str> = None;

    for version in versions {
        let latest = if is_go_prerelease_version(version) {
            &mut latest_prerelease
        } else {
            &mut latest_release
        };
        let should_replace = match *latest {
            Some(current) => {
                compare_semver_versions(version, current) == std::cmp::Ordering::Greater
            }
            None => true,
        };
        if should_replace {
            *latest = Some(version);
        }
    }

    latest_release.or(latest_prerelease)
}

/// バージョンが Go の `+incompatible` 版かどうかを判定する。
///
/// Go 本体 (`modload.filterVersions`) と同じく末尾一致で判定する。
pub(super) fn is_incompatible_version(version: &str) -> bool {
    version.ends_with("+incompatible")
}

struct IncompatibleBoundary<'a> {
    last_compatible: &'a str,
    keep: Vec<bool>,
}

impl IncompatibleBoundary<'_> {
    fn apply(self, versions: &mut Vec<&str>) {
        // @v/list の元の順序は retract の情報源や同順位の選択に使う。
        let mut keep = self.keep.into_iter();
        versions.retain(|_| keep.next().expect("one flag per version"));
    }
}

/// Go 本体の `modload.filterVersions` 相当の `+incompatible` 選別。
///
/// `@v/list` は 2019 年の修正 (golang.org/issue/34165) 以前にキャッシュされた
/// `+incompatible` タグを保持し続けるため、一覧をそのまま候補にすると
/// `github.com/libp2p/go-libp2p` が `v0.49.0` から 2018 年の `v6.0.23+incompatible` へ、
/// `github.com/russross/blackfriday` が `v1.6.0` から `v2.0.0+incompatible` へ
/// 「更新」される。`+incompatible` は prerelease ではなく build metadata なので
/// prerelease フィルタで落ちず、リリース日も古いので age フィルタも通り抜ける。
/// クライアント側のこの選別が唯一の防波堤になる。
///
/// 規則: semver 昇順で走査し、最初の `+incompatible` に到達した時点で直前の
/// compatible 版が本物の go.mod を持つなら、そこから先を候補から落とす。
/// 問い合わせ先と残す位置を同じ安定ソートで決める。片方の種類しかなければ
/// go.mod の判定も並べ替えも要らない。
fn incompatible_boundary<'a>(versions: &[&'a str]) -> Option<IncompatibleBoundary<'a>> {
    if !versions.iter().any(|v| is_incompatible_version(v))
        || versions.iter().all(|v| is_incompatible_version(v))
    {
        return None;
    }
    let mut order: Vec<usize> = (0..versions.len()).collect();
    order.sort_by(|&a, &b| compare_semver_versions(versions[a], versions[b]));
    let first = order
        .iter()
        .position(|&i| is_incompatible_version(versions[i]))?;
    let last_compatible = versions[order[first.checked_sub(1)?]];
    let mut keep = vec![true; versions.len()];
    for &i in &order[first..] {
        keep[i] = false;
    }
    Some(IncompatibleBoundary {
        last_compatible,
        keep,
    })
}

/// プロキシが合成した go.mod (= 本物の go.mod を持たない版) かどうかを判定する。
///
/// Go の `versionHasGoMod` は取得内容を `modfetch.LegacyGoMod`
/// (`module <path>` の 1 行だけ) とバイト比較する。ここでは行末・空行の差異だけを
/// 吸収し、それ以外は「本物の go.mod」として扱う。合成と誤判定すると
/// `+incompatible` を残してしまい、防ごうとしているダウングレードがそのまま起きるため、
/// 判定は安全側 (= 本物寄り) に倒す。
fn is_synthesized_go_mod(content: &str, module_path: &str) -> bool {
    let mut lines = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());

    let Some(first) = lines.next() else {
        return false;
    };
    if lines.next().is_some() {
        return false;
    }

    let Some(rest) = first.strip_prefix("module") else {
        return false;
    };
    if !rest.starts_with(char::is_whitespace) {
        return false;
    }

    // `modfile.AutoQuote` は必要なときだけ引用符を付けるため、両形式を受け付ける。
    let declared = rest.trim();
    let declared = declared
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(declared);

    declared == module_path
}

/// `go.mod` から単一版・閉区間の retract 指示を抽出する。
fn parse_retractions(content: &str) -> Vec<Retraction> {
    let mut retractions = Vec::new();
    let mut in_retract_block = false;

    for line in content.lines() {
        let logical = line.split("//").next().unwrap_or("").trim();
        if logical.is_empty() {
            continue;
        }

        // ブロック開始判定は go.mod パーサと共有する。以前は `starts_with("retract (")`
        // の文字列前方一致だったため、`retract(` (空白なし) のブロックを認識できず
        // 撤回済み版が候補に残っていた。
        if GoModParser::is_block_start(logical, "retract") {
            in_retract_block = true;
            continue;
        }
        if in_retract_block && logical == ")" {
            in_retract_block = false;
            continue;
        }

        let spec = if in_retract_block {
            logical
        } else if let Some(rest) = strip_retract_keyword(logical) {
            rest
        } else {
            continue;
        };

        if let Some(retraction) = parse_retraction_spec(spec) {
            retractions.push(retraction);
        }
    }

    retractions
}

/// go.mod の字句解析 (`x/mod/modfile/read.go` の `isIdent`) と同じ ident 文字判定。
///
/// go は空白と `(` `)` `[` `]` `{` `}` `,` を ident から除き、それ以外の印字可能な
/// 文字はトークンの一部として読む。
fn is_go_ident_char(c: char) -> bool {
    !matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ',') && !c.is_whitespace()
}

/// 単一行 `retract` 指示から、キーワードに続く指定部分を取り出す。
///
/// `isIdent` が `[` を ident 文字から除くため、`retract[v1.0.0, v1.2.0]` のように
/// ブラケットの前に空白が無くても go は `retract` + `[` の 2 トークンとして読む。
/// 以前はキーワード直後に空白を要求していたため、この記法の retract を取りこぼして
/// 撤回済みの版が更新候補に残っていた (`retract(` のブロック形式は対応済みで、
/// 同じ穴が単一行のブラケット形式だけに残っていた)。
///
/// 逆に `retract` の直後が ident 文字なら `retractfoo` のような別の綴りなので拾わない。
fn strip_retract_keyword(logical: &str) -> Option<&str> {
    let rest = logical.strip_prefix("retract")?;
    let first = rest.chars().next()?;
    (!is_go_ident_char(first)).then(|| rest.trim())
}

/// retract の単一バージョンまたは閉区間を解釈する。
fn parse_retraction_spec(spec: &str) -> Option<Retraction> {
    let spec = spec.trim();
    if let Some(inner) = spec
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
    {
        let (lower, upper) = inner.split_once(',')?;
        let lower = unquote_version(lower.trim())?;
        let upper = unquote_version(upper.trim())?;
        return Some(Retraction::Range { lower, upper });
    }

    unquote_version(spec).map(Retraction::Exact)
}

/// go.mod の ident、二重引用符、raw string で記述されたバージョンを取り出す。
fn unquote_version(version: &str) -> Option<String> {
    let version = version.trim();
    if version.is_empty() {
        return None;
    }
    let is_quoted = version.len() >= 2
        && ((version.starts_with('"') && version.ends_with('"'))
            || (version.starts_with('`') && version.ends_with('`')));
    let unquoted = if is_quoted {
        &version[1..version.len() - 1]
    } else {
        version
    };
    (!unquoted.is_empty()).then(|| unquoted.to_string())
}

/// バージョンが retract の単一版または包含範囲に該当するか判定する。
fn is_retracted(version: &str, retractions: &[Retraction]) -> bool {
    retractions.iter().any(|retraction| match retraction {
        Retraction::Exact(retracted) => {
            compare_semver_versions(version, retracted) == std::cmp::Ordering::Equal
        }
        Retraction::Range { lower, upper } => {
            compare_semver_versions(version, lower) != std::cmp::Ordering::Less
                && compare_semver_versions(version, upper) != std::cmp::Ordering::Greater
        }
    })
}

fn last_modified(response: &reqwest::Response) -> Option<DateTime<Utc>> {
    let value = response.headers().get(LAST_MODIFIED)?.to_str().ok()?;
    Some(
        DateTime::parse_from_rfc2822(value)
            .ok()?
            .with_timezone(&Utc),
    )
}

impl VersionInfoResponse {
    /// Time はコミット時刻で、タグの公開より古いことがある。
    /// proxy の .mod の日時も確かめ、どちらかが不明なら age を通さない。
    fn release_date(&self, modified: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
        let committed = self.time.as_deref()?.parse::<DateTime<Utc>>().ok()?;
        Some(committed.max(modified?))
    }
}

#[async_trait]
impl RegistryAdapter for GoProxyAdapter {
    fn language(&self) -> Language {
        Language::Go
    }

    fn registry_name(&self) -> &'static str {
        "Go Proxy"
    }

    fn cache_scope(&self) -> String {
        // 標準の proxy は従来どおりモジュール名だけで一覧と公開日を引く。
        if self.base_url == GO_PROXY_URL {
            String::new()
        } else {
            self.base_url.clone()
        }
    }

    async fn fetch_versions(&self, module: &str) -> Result<Vec<VersionInfo>, RegistryError> {
        self.fetch_versions_including(module, &[]).await
    }

    async fn fetch_versions_including(
        &self,
        module: &str,
        required: &[String],
    ) -> Result<Vec<VersionInfo>, RegistryError> {
        let prefer_incompatible = required.iter().any(|v| is_incompatible_version(v));
        // まずバージョン一覧を取得
        let list_url = self.build_list_url(module);
        let version_list = self
            .client
            .get_text(&list_url, module, self.registry_name())
            .await?;

        let mut version_strings: Vec<&str> = version_list
            .lines()
            .map(str::trim)
            .filter(|version| !version.is_empty())
            .collect();

        if version_strings.is_empty() {
            let latest_url = self.build_latest_url(module);
            let latest = self
                .client
                .get_json::<VersionInfoResponse>(&latest_url, module, self.registry_name())
                .await?;
            let latest_go_mod = self.fetch_go_mod(module, &latest.version).await?;
            let retractions = parse_retractions(&latest_go_mod);
            return if is_retracted(&latest.version, &retractions) {
                Ok(Vec::new())
            } else {
                let url = self.build_mod_url(module, &latest.version);
                let modified = self.mod_dates.lock().unwrap().get(&url).copied().flatten();
                let date = latest.release_date(modified);
                Ok(vec![VersionInfo::with_released_at(latest.version, date)])
            };
        }

        // `+incompatible` を候補に残すかどうかを Go 本体と同じ規則で決める。
        // 判定に使う go.mod は、後段の retract 情報源と同じ版になることが多い
        // (どちらも「最も新しい compatible 版」) ので取得結果を控えて使い回す。
        let mut cached_go_mod: Option<(&str, String)> = None;
        if !prefer_incompatible && let Some(boundary) = incompatible_boundary(&version_strings) {
            let last_compatible = boundary.last_compatible;
            match self.fetch_go_mod(module, last_compatible).await {
                Ok(go_mod) => {
                    if !is_synthesized_go_mod(&go_mod, module) {
                        boundary.apply(&mut version_strings);
                    }
                    cached_go_mod = Some((last_compatible, go_mod));
                }
                // 判定材料を取れないときは古いタグへの更新を避ける。
                Err(_) => boundary.apply(&mut version_strings),
            }
        }
        let candidates = version_strings;

        // retract 情報源は `+incompatible` を落とした後の一覧から選ぶ。フィルタ前から
        // 選ぶと `github.com/libp2p/go-libp2p` では `v6.0.23+incompatible` の
        // 合成 go.mod を読んでしまい、`v0.49.0` の go.mod にある本物の retract を
        // 取りこぼす。
        let latest_version = latest_version_for_retractions(candidates.iter().copied())
            .ok_or_else(|| RegistryError::InvalidResponse {
                package: module.to_string(),
                registry: self.registry_name().to_string(),
                message: "retract 情報を取得する最新バージョンを決定できません".to_string(),
            })?;
        let latest_go_mod = match cached_go_mod {
            Some((version, go_mod)) if version == latest_version => go_mod,
            _ => self.fetch_go_mod(module, latest_version).await?,
        };
        let retractions = parse_retractions(&latest_go_mod);

        // 一覧は数千件になりうる。公開日が要る版は judge が絞った後で問い合わせる。
        let mut versions: Vec<_> = candidates
            .into_iter()
            .filter(|version| !is_retracted(version, &retractions))
            .map(VersionInfo::undated)
            .collect();

        // バージョンでソート
        VersionInfo::sort_registry_versions(&mut versions);

        Ok(versions)
    }

    async fn fetch_release_date(
        &self,
        module: &str,
        version: &str,
    ) -> Result<Option<DateTime<Utc>>, RegistryError> {
        let registry = self.registry_name();
        let mod_url = self.build_mod_url(module, version);
        let cached = self.mod_dates.lock().unwrap().get(&mod_url).copied();
        if cached == Some(None) {
            // 一覧取得時に Last-Modified が無いと分かっていれば、.info を読んでも確定できない。
            return Ok(None);
        }
        let url = self.build_info_url(module, version);
        // 404 の版だけを候補から外す。通信やレート制限の失敗は隠さない (#95)。
        let info = match self
            .client
            .get_json::<VersionInfoResponse>(&url, module, registry)
            .await
        {
            Ok(info) => info,
            Err(RegistryError::PackageNotFound { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        if info.version != version {
            return Err(RegistryError::InvalidResponse {
                package: module.to_string(),
                registry: registry.to_string(),
                message: format!("unexpected version {} for {version}", info.version),
            });
        }
        let modified = match cached {
            Some(date) => date,
            None => match self
                .client
                .get_with_context(&mod_url, module, registry)
                .await
            {
                Ok(response) => last_modified(&response),
                Err(RegistryError::PackageNotFound { .. }) => return Ok(None),
                Err(error) => return Err(error),
            },
        };
        Ok(info.release_date(modified))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn manifests_share_go_mod_dates_only_within_one_proxy_and_run() {
        use crate::registry::versions::VersionFetcher;
        use crate::test_support::http::serve_responses;

        let list = (
            "GET /example.com/mod/@v/list ",
            "200 OK\r\n",
            "v1.0.0\nv1.1.0\nv1.2.0\nv2.0.0+incompatible\n",
        );
        let go_mod = |headers| {
            (
                "GET /example.com/mod/@v/v1.2.0.mod ",
                headers,
                "module example.com/mod\nretract v1.1.0\n",
            )
        };
        let (proxy, requests) = serve_responses(vec![
            list,
            go_mod("200 OK\r\nLast-Modified: Fri, 02 Jan 2026 00:00:00 GMT\r\n"),
            (
                "GET /example.com/mod/@v/v1.2.0.info ",
                "200 OK\r\n",
                r#"{"Version":"v1.2.0","Time":"2026-01-01T00:00:00Z"}"#,
            ),
            // 次の実行では同じ proxy から一覧を取り直す。日時がなければ .info も不要。
            list,
            go_mod("200 OK\r\n"),
        ]);
        let (other_proxy, other_requests) = serve_responses(vec![list, go_mod("200 OK\r\n")]);
        let run = VersionFetcher::new(2, 1);
        let next_run = VersionFetcher::new(2, 1);
        let client = HttpClient::new().unwrap();
        for (fetcher, base, expected) in [
            (&run, &proxy, Some("2026-01-02T00:00:00Z")),
            (&run, &other_proxy, None),
            (&next_run, &proxy, None),
        ] {
            let manifest =
                || fetcher.source_adapter(GoProxyAdapter::with_base_url(client.clone(), base));
            let first = manifest();
            let versions = fetcher
                .fetch(first.as_ref(), "example.com/mod")
                .await
                .unwrap();
            assert_eq!(
                versions
                    .iter()
                    .map(|v| v.version.as_str())
                    .collect::<Vec<_>>(),
                ["v1.0.0", "v1.2.0"]
            );
            // 一覧を取得した go.mod とは別の go.mod が初めて候補の公開日を確かめる。
            let second = manifest();
            let cached = fetcher
                .fetch(second.as_ref(), "example.com/mod")
                .await
                .unwrap();
            assert!(std::sync::Arc::ptr_eq(&versions, &cached));
            let date = fetcher
                .release_date(second.as_ref(), "example.com/mod", "v1.2.0")
                .await
                .unwrap();
            assert_eq!(date, expected.map(|d| d.parse::<DateTime<Utc>>().unwrap()));
        }
        requests.join().unwrap();
        other_requests.join().unwrap();
    }

    #[tokio::test]
    async fn incompatible_requirement_keeps_legacy_tags_but_honors_retractions() {
        let base = crate::test_support::http::serve_routes(vec![
            (
                "/example.com/mod/@v/list",
                "200 OK\r\n",
                "v1.1.0\nv2.0.0+incompatible\nv2.1.0+incompatible\nv2.2.0+incompatible\n",
            ),
            (
                "/example.com/mod/@v/v1.1.0.mod",
                "200 OK\r\n",
                "module example.com/mod\ngo 1.23\n",
            ),
            (
                "/example.com/mod/@v/v2.2.0+incompatible.mod",
                "200 OK\r\n",
                "module example.com/mod\nretract v2.2.0+incompatible\n",
            ),
        ]);
        let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);
        for (current, expected) in [
            ("v1.0.0", vec!["v1.1.0"]),
            (
                "v2.0.0+incompatible",
                vec!["v1.1.0", "v2.0.0+incompatible", "v2.1.0+incompatible"],
            ),
        ] {
            let versions = adapter
                .fetch_versions_including("example.com/mod", &[current.to_owned()])
                .await
                .unwrap();
            assert_eq!(
                versions.into_iter().map(|v| v.version).collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn test_go_proxy_adapter_language() {
        let client = HttpClient::new().unwrap();
        let adapter = GoProxyAdapter::new(client);
        assert_eq!(adapter.language(), Language::Go);
    }

    #[test]
    fn test_go_proxy_adapter_registry_name() {
        let client = HttpClient::new().unwrap();
        let adapter = GoProxyAdapter::new(client);
        assert_eq!(adapter.registry_name(), "Go Proxy");
    }

    #[test]
    fn test_encode_module_path_simple() {
        let adapter = GoProxyAdapter::new(HttpClient::new().unwrap());
        assert_eq!(
            adapter.module_url("github.com/gin-gonic/gin"),
            "https://proxy.golang.org/github.com/gin-gonic/gin"
        );
    }

    #[test]
    fn test_encode_module_path_with_uppercase() {
        // 大文字は !小文字 にエンコードされるべき
        let adapter = GoProxyAdapter::new(HttpClient::new().unwrap());
        assert_eq!(
            adapter.module_url("github.com/Azure/azure-sdk-for-go"),
            "https://proxy.golang.org/github.com/!azure/azure-sdk-for-go"
        );
    }

    /// `v1.1.0` の `.info` に `status` を返す proxy
    fn proxy_with_info_status(status: &'static str) -> GoProxyAdapter {
        use crate::test_support::http::serve_routes;
        let base = serve_routes(vec![("/example.com/mod/@v/v1.1.0.info", status, "")]);
        GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base)
    }

    #[tokio::test]
    async fn listing_does_not_fetch_info_and_keeps_retract_and_incompatible_filters() {
        let (base, requests) = crate::test_support::http::serve_responses(vec![
            (
                "GET /example.com/mod/@v/list ",
                "200 OK\r\n",
                "v1.0.0\nv1.1.0\nv1.2.0\nv2.0.0+incompatible\n",
            ),
            (
                "GET /example.com/mod/@v/v1.2.0.mod ",
                "200 OK\r\n",
                "module example.com/mod\nretract v1.1.0\n",
            ),
        ]);
        let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);
        let versions = adapter.fetch_versions("example.com/mod").await.unwrap();
        assert_eq!(
            versions
                .iter()
                .map(|v| v.version.as_str())
                .collect::<Vec<_>>(),
            ["v1.0.0", "v1.2.0"]
        );
        assert!(versions.iter().all(|v| v.released_at.is_none()));
        requests.join().unwrap();
    }

    #[tokio::test]
    async fn synthesized_or_missing_mod_selects_the_expected_retract_source() {
        for synthesized in [true, false] {
            let compatible = "GET /example.com/mod/@v/v1.2.0.mod ";
            let incompatible = "GET /example.com/mod/@v/v2.0.0+incompatible.mod ";
            let (base, requests) = crate::test_support::http::serve_responses(vec![
                (
                    "GET /example.com/mod/@v/list ",
                    "200 OK\r\n",
                    "v1.2.0\nv2.0.0+incompatible\nv1.0.0\n",
                ),
                if synthesized {
                    (compatible, "200 OK\r\n", "module example.com/mod\n")
                } else {
                    (compatible, "404 Not Found\r\n", "")
                },
                (
                    if synthesized {
                        incompatible
                    } else {
                        compatible
                    },
                    "200 OK\r\n",
                    "module example.com/mod\nretract v1.0.0\n",
                ),
            ]);
            let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);
            let versions = adapter.fetch_versions("example.com/mod").await.unwrap();
            let mut expected = vec!["v1.2.0"];
            if synthesized {
                expected.push("v2.0.0+incompatible");
            }
            assert_eq!(
                versions
                    .iter()
                    .map(|v| v.version.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(versions.iter().all(|v| v.released_at.is_none()));
            requests.join().unwrap();
        }
    }

    #[tokio::test]
    async fn latest_fallback_does_not_trust_commit_time_alone() {
        let base = crate::test_support::http::serve_routes(vec![
            ("/example.com/mod/@v/list", "200 OK\r\n", ""),
            (
                "/example.com/mod/@latest",
                "200 OK\r\n",
                r#"{"Version":"v0.0.0-20260101000000-abcdef123456","Time":"2026-01-01T00:00:00Z"}"#,
            ),
            (
                "/example.com/mod/@v/v0.0.0-20260101000000-abcdef123456.mod",
                "200 OK\r\n",
                "module example.com/mod\n",
            ),
        ]);
        let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);
        let versions = adapter.fetch_versions("example.com/mod").await.unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].released_at, None);
    }

    #[tokio::test]
    async fn release_date_needs_last_modified_and_never_predates_the_commit() {
        for (headers, expected) in [
            (
                "200 OK\r\nLast-Modified: Fri, 02 Jan 2026 00:00:00 GMT\r\n",
                Some("2026-01-02T00:00:00Z"),
            ),
            (
                "200 OK\r\nLast-Modified: Wed, 31 Dec 2025 00:00:00 GMT\r\n",
                Some("2026-01-01T00:00:00Z"),
            ),
            ("200 OK\r\n", None),
            ("200 OK\r\nLast-Modified: bad date\r\n", None),
            (
                "404 Not Found\r\nLast-Modified: Fri, 02 Jan 2026 00:00:00 GMT\r\n",
                None,
            ),
        ] {
            let base = crate::test_support::http::serve_routes(vec![
                (
                    "/example.com/mod/@v/v1.0.0.info",
                    "200 OK\r\n",
                    r#"{"Version":"v1.0.0","Time":"2026-01-01T00:00:00Z"}"#,
                ),
                (
                    "/example.com/mod/@v/v1.0.0.mod",
                    headers,
                    "module example.com/mod\n",
                ),
            ]);
            let adapter = GoProxyAdapter::with_base_url(HttpClient::new().unwrap(), &base);
            let date = adapter
                .fetch_release_date("example.com/mod", "v1.0.0")
                .await
                .unwrap();
            assert_eq!(
                date,
                expected.map(|d| d.parse::<DateTime<Utc>>().unwrap()),
                "{headers}"
            );
        }
    }

    /// Issue #95: 404 以外の理由で `.info` を取れない版があれば、部分的な一覧で判定せず、
    /// 依存の取得の失敗にする。以前は黙って一覧から外し、新しい版が欠けて「更新なし」に見えた。
    #[tokio::test]
    async fn a_failed_info_request_fails_the_whole_lookup() {
        let adapter = proxy_with_info_status("403 Forbidden\r\n");
        let result = adapter
            .fetch_release_date("example.com/mod", "v1.1.0")
            .await;
        assert!(
            matches!(result, Err(RegistryError::NetworkError { .. })),
            "{result:?}"
        );
    }

    /// `.info` がない (404) 版は公開日不明として次の候補へ進む。
    #[tokio::test]
    async fn a_missing_info_skips_only_that_version() {
        let adapter = proxy_with_info_status("404 Not Found\r\n");
        assert_eq!(
            adapter
                .fetch_release_date("example.com/mod", "v1.1.0")
                .await
                .unwrap(),
            None
        );
    }

    #[test]
    fn test_build_list_url() {
        let client = HttpClient::new().unwrap();
        let adapter = GoProxyAdapter::new(client);
        assert_eq!(
            adapter.build_list_url("github.com/gin-gonic/gin"),
            "https://proxy.golang.org/github.com/gin-gonic/gin/@v/list"
        );
    }

    #[test]
    fn test_build_info_url() {
        let client = HttpClient::new().unwrap();
        let adapter = GoProxyAdapter::new(client);
        assert_eq!(
            adapter.build_info_url("github.com/gin-gonic/gin", "v1.9.0"),
            "https://proxy.golang.org/github.com/gin-gonic/gin/@v/v1.9.0.info"
        );
    }

    /// バグ回帰テスト: Go Module Proxy プロトコルは `$version` も case-encode する。
    /// 以前はモジュールパスにしか適用していなかったため、`v1.0.0-RC1` のような
    /// 大文字入りバージョンの `.info` 取得が 404 になり候補から silent に欠落していた。
    #[test]
    fn test_case_encode_version_with_uppercase() {
        assert_eq!(GoProxyAdapter::case_encode("v1.0.0-RC1"), "v1.0.0-!r!c1");
    }

    #[test]
    fn test_case_encode_lowercase_unchanged() {
        assert_eq!(GoProxyAdapter::case_encode("v1.9.0"), "v1.9.0");
        assert_eq!(
            GoProxyAdapter::case_encode("v1.2.3-beta.1"),
            "v1.2.3-beta.1"
        );
    }

    #[test]
    fn test_build_info_url_encodes_version_case() {
        let client = HttpClient::new().unwrap();
        let adapter = GoProxyAdapter::new(client);
        assert_eq!(
            adapter.build_info_url("github.com/gin-gonic/gin", "v1.0.0-RC1"),
            "https://proxy.golang.org/github.com/gin-gonic/gin/@v/v1.0.0-!r!c1.info"
        );
    }

    #[test]
    fn test_build_info_url_encodes_both_module_and_version() {
        let client = HttpClient::new().unwrap();
        let adapter = GoProxyAdapter::new(client);
        assert_eq!(
            adapter.build_info_url("github.com/Azure/azure-sdk-for-go", "v1.0.0-RC1"),
            "https://proxy.golang.org/github.com/!azure/azure-sdk-for-go/@v/v1.0.0-!r!c1.info"
        );
    }

    #[test]
    fn test_build_mod_url_encodes_both_module_and_version() {
        let client = HttpClient::new().unwrap();
        let adapter = GoProxyAdapter::new(client);
        assert_eq!(
            adapter.build_mod_url("github.com/Azure/azure-sdk-for-go", "v1.0.0-RC1"),
            "https://proxy.golang.org/github.com/!azure/azure-sdk-for-go/@v/v1.0.0-!r!c1.mod"
        );
    }

    #[test]
    fn test_build_latest_url_encodes_module() {
        let client = HttpClient::new().unwrap();
        let adapter = GoProxyAdapter::new(client);
        assert_eq!(
            adapter.build_latest_url("github.com/Azure/azure-sdk-for-go"),
            "https://proxy.golang.org/github.com/!azure/azure-sdk-for-go/@latest"
        );
    }

    #[test]
    fn test_info_without_time_has_unknown_release_date() {
        let response: VersionInfoResponse =
            serde_json::from_str(r#"{"Version":"v0.0.0-20240101000000-abcdef123456"}"#).unwrap();
        assert_eq!(response.release_date(Some(DateTime::UNIX_EPOCH)), None);
    }

    #[test]
    fn test_info_with_invalid_time_has_unknown_release_date() {
        let response = VersionInfoResponse {
            version: "v1.0.0".to_string(),
            time: Some("not-a-date".to_string()),
        };
        assert_eq!(response.release_date(Some(DateTime::UNIX_EPOCH)), None);
    }

    #[test]
    fn test_latest_version_for_retractions_prefers_release() {
        let versions = ["v1.9.0", "v2.0.0-rc.1", "v1.10.0"];
        assert_eq!(latest_version_for_retractions(versions), Some("v1.10.0"));
    }

    #[test]
    fn test_latest_version_for_retractions_uses_prerelease_without_release() {
        let versions = ["v2.0.0-beta.1", "v2.0.0-rc.1"];
        assert_eq!(
            latest_version_for_retractions(versions),
            Some("v2.0.0-rc.1")
        );
    }

    /// Go の `semver.Prerelease(v) != ""` と同じ判定になっていること。
    #[test]
    fn test_is_go_prerelease_version_matches_go_semver() {
        // 純数値の prerelease も prerelease (汎用ヒューリスティックでは release 扱い)
        assert!(is_go_prerelease_version("v1.2.3-1"));
        assert!(is_go_prerelease_version("v2.0.0-rc.1"));
        // 疑似バージョンも prerelease
        assert!(is_go_prerelease_version(
            "v0.0.0-20191109021931-daa7c04131f5"
        ));
        assert!(!is_go_prerelease_version("v1.2.3"));
        // build metadata は prerelease ではない (`+incompatible` を含む)
        assert!(!is_go_prerelease_version("v6.0.23+incompatible"));
        assert!(!is_go_prerelease_version("v1.2.3+build-1"));
    }

    /// バグ回帰テスト: retract 情報源の選定だけが汎用の `is_prerelease_version`
    /// (識別子ヒューリスティック) を使っていたため、`v1.2.3-1` のような純数値
    /// prerelease を release と誤判定し、Go 本体 (`modload.filterVersions` は
    /// `semver.Prerelease(v) != ""` で判定) と違う版の go.mod を情報源にしていた。
    #[test]
    fn test_latest_version_for_retractions_treats_numeric_prerelease_as_prerelease() {
        let versions = ["v1.0.0", "v1.2.3-1"];
        assert_eq!(latest_version_for_retractions(versions), Some("v1.0.0"));

        // 安定版が無ければ従来どおり最上位のプレリリースを選ぶ
        let prereleases = ["v1.2.3-1", "v1.2.3-2"];
        assert_eq!(
            latest_version_for_retractions(prereleases),
            Some("v1.2.3-2")
        );
    }

    #[test]
    fn test_parse_retractions_supports_single_block_range_and_quotes() {
        let content = r#"
module example.com/lib

retract v1.0.0 // 誤って公開した版
retract (
    [v1.1.0, v1.2.0]
    "v1.3.0"
    [`v1.4.0`, "v1.5.0"]
)
"#;

        assert_eq!(
            parse_retractions(content),
            vec![
                Retraction::Exact("v1.0.0".to_string()),
                Retraction::Range {
                    lower: "v1.1.0".to_string(),
                    upper: "v1.2.0".to_string(),
                },
                Retraction::Exact("v1.3.0".to_string()),
                Retraction::Range {
                    lower: "v1.4.0".to_string(),
                    upper: "v1.5.0".to_string(),
                },
            ]
        );
    }

    fn filter_incompatible_versions<'a>(versions: &[&'a str], has_go_mod: bool) -> Vec<&'a str> {
        let mut candidates = versions.to_vec();
        if let Some(boundary) = incompatible_boundary(versions)
            && has_go_mod
        {
            boundary.apply(&mut candidates);
        }
        candidates
    }

    #[test]
    fn incompatible_boundary_keeps_the_order_of_ties() {
        let versions = ["v2.0.0", "v1.0.0", "v2.0.0+incompatible", "v2.0.0+later"];
        let boundary = incompatible_boundary(&versions).unwrap();
        assert_eq!(boundary.last_compatible, "v2.0.0");
        let mut candidates = versions.to_vec();
        boundary.apply(&mut candidates);
        assert_eq!(candidates, ["v2.0.0", "v1.0.0"]);
        assert!(incompatible_boundary(&["v2.0.0+incompatible", "v2.0.0"]).is_none());
    }

    /// バグ回帰テスト: `github.com/libp2p/go-libp2p` の実データ。
    /// `@v/list` の最大安定版は 2018 年の `v6.0.23+incompatible` だが、
    /// `v0.49.0` が本物の go.mod を持つため Go は `+incompatible` を全部捨てる。
    /// 以前は選別が無く、`v0.49.0` から 8 年前の版へ「更新」していた。
    #[test]
    fn test_filter_incompatible_drops_when_last_compatible_has_go_mod() {
        let versions = [
            "v0.48.0",
            "v2.0.0+incompatible",
            "v0.49.0",
            "v6.0.23+incompatible",
        ];

        assert_eq!(
            incompatible_boundary(&versions).map(|b| b.last_compatible),
            Some("v0.49.0")
        );
        assert_eq!(
            filter_incompatible_versions(&versions, true),
            vec!["v0.48.0", "v0.49.0"]
        );
    }

    /// 直前の compatible 版が合成 go.mod しか持たない (= モジュール以前の major タグ運用)
    /// なら、Go と同じく `+incompatible` を候補に残す。
    #[test]
    fn test_filter_incompatible_keeps_when_last_compatible_lacks_go_mod() {
        let versions = [
            "v0.48.0",
            "v2.0.0+incompatible",
            "v0.49.0",
            "v6.0.23+incompatible",
        ];

        assert_eq!(
            filter_incompatible_versions(&versions, false),
            versions.to_vec()
        );
    }

    /// `+incompatible` しか無い一覧では判定対象の compatible 版が存在しないため、
    /// 候補が全滅しないよう `+incompatible` をそのまま残す。
    #[test]
    fn test_filter_incompatible_keeps_incompatible_only_list() {
        let versions = ["v3.0.0+incompatible", "v2.0.0+incompatible"];

        assert_eq!(
            incompatible_boundary(&versions).map(|b| b.last_compatible),
            None
        );
        // 判定対象が無いので `false` を渡す運用だが、`true` でも落とさないこと
        assert_eq!(
            filter_incompatible_versions(&versions, false),
            versions.to_vec()
        );
        assert_eq!(
            filter_incompatible_versions(&versions, true),
            versions.to_vec()
        );
    }

    /// `+incompatible` を含まない一覧は素通しする。
    #[test]
    fn test_filter_incompatible_keeps_compatible_only_list() {
        let versions = ["v1.6.0", "v1.5.3", "v2.0.0-rc.1"];

        assert_eq!(
            incompatible_boundary(&versions).map(|b| b.last_compatible),
            None
        );
        assert_eq!(
            filter_incompatible_versions(&versions, true),
            versions.to_vec()
        );
    }

    /// Go は compatible なプレリリースを `+incompatible` リリースより優先する
    /// （仕様上も、互換性のない安定版より互換性のあるプレリリースを優先する）。
    #[test]
    fn test_filter_incompatible_prefers_compatible_prerelease() {
        let versions = ["v1.6.0", "v1.7.0-rc.1", "v2.0.0+incompatible"];

        assert_eq!(
            incompatible_boundary(&versions).map(|b| b.last_compatible),
            Some("v1.7.0-rc.1")
        );
        assert_eq!(
            filter_incompatible_versions(&versions, true),
            vec!["v1.6.0", "v1.7.0-rc.1"]
        );
    }

    /// バグ回帰テスト (副次): retract 情報源をフィルタ前の一覧から選ぶと、
    /// `v6.0.23+incompatible` の合成 go.mod を読んで本物の retract を取りこぼす。
    #[test]
    fn test_latest_version_for_retractions_uses_filtered_candidates() {
        let versions = ["v0.49.0", "v6.0.23+incompatible"];

        // `+incompatible` は build metadata なので prerelease 扱いされず最大版になる
        assert_eq!(
            latest_version_for_retractions(versions),
            Some("v6.0.23+incompatible")
        );

        let candidates = filter_incompatible_versions(&versions, true);
        assert_eq!(
            latest_version_for_retractions(candidates.iter().copied()),
            Some("v0.49.0")
        );
    }

    #[test]
    fn test_is_synthesized_go_mod_detects_legacy_go_mod() {
        // プロキシが合成する go.mod は `module <path>` の 1 行だけ
        assert!(is_synthesized_go_mod(
            "module github.com/libp2p/go-libp2p\n",
            "github.com/libp2p/go-libp2p"
        ));
        // CRLF・前後の空行は差異として扱わない
        assert!(is_synthesized_go_mod(
            "\r\nmodule github.com/x/y\r\n\r\n",
            "github.com/x/y"
        ));
        // 引用符付きの module 行も合成形
        assert!(is_synthesized_go_mod(
            "module \"github.com/x/y\"\n",
            "github.com/x/y"
        ));
    }

    #[test]
    fn test_is_synthesized_go_mod_treats_ambiguous_content_as_real() {
        // `go` 行などがあれば本物の go.mod
        assert!(!is_synthesized_go_mod(
            "module github.com/x/y\n\ngo 1.21\n",
            "github.com/x/y"
        ));
        // 別モジュールの go.mod は合成形ではない
        assert!(!is_synthesized_go_mod(
            "module github.com/other/mod\n",
            "github.com/x/y"
        ));
        // 判定できない入力は安全側 (本物扱い = `+incompatible` を落とす) へ倒す
        assert!(!is_synthesized_go_mod("", "github.com/x/y"));
        assert!(!is_synthesized_go_mod(
            "modulegithub.com/x/y\n",
            "github.com/x/y"
        ));
    }

    /// バグ回帰テスト: `retract(` (空白なし) のブロックを認識できず、
    /// 撤回済み版が候補に残っていた。
    #[test]
    fn test_parse_retractions_supports_block_without_space() {
        let content = r#"
module example.com/lib

retract(
    v1.0.0
    [v1.1.0, v1.2.0]
)
"#;

        assert_eq!(
            parse_retractions(content),
            vec![
                Retraction::Exact("v1.0.0".to_string()),
                Retraction::Range {
                    lower: "v1.1.0".to_string(),
                    upper: "v1.2.0".to_string(),
                },
            ]
        );
    }

    /// `retract` とバージョンがタブ区切りの単一行指定も解釈する。
    #[test]
    fn test_parse_retractions_supports_tab_separated_single_line() {
        assert_eq!(
            parse_retractions("module example.com/lib\n\nretract\tv1.0.0\n"),
            vec![Retraction::Exact("v1.0.0".to_string())]
        );
    }

    /// バグ回帰テスト: `retract` の直後に空白を要求していたため、
    /// `retract[v1.0.0, v1.2.0]` (ブラケット前に空白なし) を取りこぼしていた。
    /// go の `isIdent` は `[` を ident 文字から除くので、この記法も
    /// `retract` + `[` の 2 トークンとして正しく読まれる
    /// (`retract(` のブロック形式は対応済みで、単一行だけに穴が残っていた)。
    #[test]
    fn test_parse_retractions_supports_bracket_without_space() {
        let content = r#"
module example.com/lib

retract[v1.0.0, v1.2.0]
retract["v1.4.0", `v1.5.0`] // 引用符付きも同様
"#;

        assert_eq!(
            parse_retractions(content),
            vec![
                Retraction::Range {
                    lower: "v1.0.0".to_string(),
                    upper: "v1.2.0".to_string(),
                },
                Retraction::Range {
                    lower: "v1.4.0".to_string(),
                    upper: "v1.5.0".to_string(),
                },
            ]
        );
    }

    /// `retract` を接頭辞に持つだけの別ディレクティブは拾わない。
    #[test]
    fn test_parse_retractions_ignores_similar_directive() {
        assert!(parse_retractions("retracted v1.0.0\nretractions (\n)\n").is_empty());
    }

    #[test]
    fn test_is_retracted_matches_exact_and_inclusive_range() {
        let retractions = vec![
            Retraction::Exact("v1.0.0".to_string()),
            Retraction::Range {
                lower: "v1.2.0".to_string(),
                upper: "v1.4.0".to_string(),
            },
        ];

        assert!(is_retracted("1.0.0", &retractions));
        assert!(is_retracted("v1.2.0", &retractions));
        assert!(is_retracted("v1.3.0", &retractions));
        assert!(is_retracted("v1.4.0", &retractions));
        assert!(!is_retracted("v1.1.0", &retractions));
        assert!(!is_retracted("v1.4.1", &retractions));
    }
}
