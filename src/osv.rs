//! OSV.dev API による脆弱性チェック
//!
//! 候補バージョンを <https://api.osv.dev/v1/query> に問い合わせ、
//! 既知の脆弱性が報告されていないか判定する。同時に待っている照会は
//! <https://api.osv.dev/v1/querybatch> でまとめて問い合わせる。
//!
//! API はパブリックで、認証トークンは不要。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use crate::registry::HttpClient;
use reqwest::Client;
use tokio::sync::{OnceCell, Semaphore, oneshot, watch};

mod policy;
pub(crate) use policy::Assessment;
pub use policy::{Advisory, AdvisoryGroup, RiskTradeoff, Severity};

/// 照会の鍵 (エコシステム, 名前, 版)
type LookupKey = (String, String, String);

/// 先読み、通常の照会、フォールバックで、キャッシュと OSV の要求・応答に同じ名前を使う。
/// マニフェストの更新と表示には元の依存名を残す。
fn lookup_key(ecosystem: &str, name: &str, version: &str) -> LookupKey {
    let package = match (ecosystem, name) {
        ("Packagist", _) => name.to_ascii_lowercase(),
        ("Maven", crate::manifest::GRADLE_WRAPPER_PACKAGE) => "org.gradle:gradle-core".into(),
        _ => name.to_owned(),
    };
    (ecosystem.to_owned(), package, version.to_owned())
}

/// 照会の結果を (エコシステム, 名前, 版) ごとに持つ。同じ版を同時に問い合わせたとき
/// (先に [`OsvChecker::prefetch`] で始めた照会も) は先の照会を待ち、結果を分け合う。
/// 失敗は、それを受け取った呼び出しがキャッシュから外すので、次の呼び出しが問い合わせ直す。
type AdvisoryCache = HashMap<LookupKey, Arc<AdvisoryEntry>>;

#[derive(Debug, Default)]
struct AdvisoryEntry {
    result: OnceCell<Result<Vec<Advisory>, String>>,
    /// フォールバックが先に予約した版。まとめた照会が終わるまで、個別照会の枠は取らない。
    fallback: Option<watch::Receiver<Option<Vec<RecordId>>>>,
}

#[cfg(test)]
type MockAdvisories = HashMap<String, Result<Vec<Advisory>, String>>;

/// OSV.dev API の起点
const OSV_API_URL: &str = "https://api.osv.dev/v1";

/// OSV へ同時に送る要求の上限。枠が埋まっている間に来た照会は待ち行列に積み、枠が空いたら
/// /v1/querybatch でまとめて送る。同時の照会が枠より少なければ、1 件ずつ /v1/query で
/// 問い合わせる (以前の依存の並列度の上限と同じ数)。
const MAX_CONCURRENT_REQUESTS: usize = 16;

/// 1 回の /v1/querybatch で送る照会の上限。API の文書に上限は無いが、件数が多いほど
/// 応答が遅れるので、大きな待ち行列は分けて、空いた枠で並列に送る
/// (`benchmarks/osv-querybatch/`)。
pub(crate) const MAX_BATCH_QUERIES: usize = 100;

/// 1 つの照会で読む /v1/query のページの上限。OSV は記録が 1,000 件を超えるか、照会が
/// 20 秒を超えると続きのページを返す。トークンを返し続ける応答で止まらなくならないよう、
/// これを超えたら照会の失敗にする
const MAX_QUERY_PAGES: usize = 20;

/// API 呼び出しのタイムアウト
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// TCP 接続確立のタイムアウト
///
/// 全体タイムアウトとは別に接続確立だけを短く切り、経路が塞がれている環境で
/// 依存 1 件ごとに `REQUEST_TIMEOUT` いっぱい待たされるのを防ぐ。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 単一バージョンの脆弱性チェッカ。
///
/// `reqwest::Client` を共有して keep-alive を効かせる。
#[derive(Debug, Clone)]
pub struct OsvChecker {
    client: HttpClient,
    /// API の起点 (テストでは手元のサーバへ向ける)
    api_url: Arc<str>,
    cache: Arc<tokio::sync::Mutex<AdvisoryCache>>,
    records: Arc<tokio::sync::Mutex<RecordCache>>,
    requests: Arc<RequestQueue>,
    #[cfg(test)]
    mock_versions: Option<Arc<MockAdvisories>>,
}

/// 送るのを待っている照会と、OSV へ同時に送る要求の枠
#[derive(Debug)]
struct RequestQueue {
    waiting: std::sync::Mutex<Vec<WaitingLookup>>,
    slots: Semaphore,
}

/// 送るのを待っている照会と、その答えの返し先
#[derive(Debug)]
struct WaitingLookup {
    key: LookupKey,
    reply: oneshot::Sender<Reply>,
}

/// まとめて送った照会への答え
#[derive(Debug)]
enum Reply {
    /// 結果が決まった
    Done(Result<Vec<Advisory>, String>),
    /// querybatch では決まらなかった (記録がある・続きのページがある・まとめた要求を断られた)。
    /// /v1/query で詳しく問い合わせる
    Query,
}

/// /v1/querybatch で結果を得られなかった理由
enum BatchError {
    /// 要求を断られたか、応答を解釈できなかった。照会ごとに /v1/query で問い合わせ直す
    Rejected,
    /// 通信の失敗やサーバの障害。まとめた照会すべてをこのエラーで失敗にする
    Failed(String),
}

impl RequestQueue {
    fn new(slots: usize) -> Self {
        Self {
            waiting: std::sync::Mutex::new(Vec::new()),
            slots: Semaphore::new(slots),
        }
    }

    fn push(&self, lookup: WaitingLookup) {
        self.waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(lookup);
    }

    /// 先に積まれた照会から最大 [`MAX_BATCH_QUERIES`] 件を取り出す。
    fn take(&self) -> Vec<WaitingLookup> {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        let count = waiting.len().min(MAX_BATCH_QUERIES);
        waiting.drain(..count).collect()
    }
}

#[derive(Debug, Serialize)]
struct OsvPackageRef<'a> {
    name: &'a str,
    ecosystem: &'a str,
}

#[derive(Debug, Serialize)]
struct OsvQuery<'a> {
    package: OsvPackageRef<'a>,
    version: &'a str,
    /// 続きのページを取るときに、前の応答の `next_page_token` を入れる
    #[serde(skip_serializing_if = "Option::is_none")]
    page_token: Option<&'a str>,
}

impl<'a> OsvQuery<'a> {
    fn new(key: &'a LookupKey) -> Self {
        let (ecosystem, name, version) = key;
        Self {
            package: OsvPackageRef { name, ecosystem },
            version,
            page_token: None,
        }
    }
}

#[derive(Debug, Serialize)]
struct OsvBatchQuery<'a> {
    queries: Vec<OsvQuery<'a>>,
}

#[derive(Debug, Deserialize)]
struct OsvBatchResponse {
    #[serde(default)]
    results: Vec<OsvBatchResult>,
}

/// 一括照会だけで安全と判断せず、同じ ID と更新時刻の詳細がそろった版だけを再利用する。
#[derive(Debug, Default)]
struct RecordCache {
    // ID ごとに更新日時を区別する。一括照会は完全一致、修正版の表示は該当 ID の全履歴を使う。
    details: HashMap<String, BTreeMap<String, Arc<OsvVuln>>>,
}

#[derive(Debug, Deserialize, Hash, PartialEq, Eq)]
struct RecordId {
    #[serde(default)]
    id: String,
    #[serde(default)]
    modified: String,
}

impl RecordCache {
    fn insert_detail(&mut self, record: &OsvVuln) {
        if !record.id.is_empty() && !record.modified.is_empty() {
            self.details
                .entry(record.id.clone())
                .or_default()
                .entry(record.modified.clone())
                .or_insert_with(|| Arc::new(record.clone()));
        }
    }

    fn details_for(&self, ids: &HashSet<&str>) -> Vec<Arc<OsvVuln>> {
        ids.iter()
            .filter_map(|id| self.details.get(*id))
            .flat_map(BTreeMap::values)
            .filter(|record| record.withdrawn.is_none())
            .cloned()
            .collect()
    }

    fn resolve(&self, key: &LookupKey, ids: &[RecordId]) -> Option<Vec<Advisory>> {
        let mut records = Vec::new();
        for id in ids {
            let record = self.details.get(&id.id)?.get(&id.modified)?;
            if record.withdrawn.is_none() && !record.informational(&key.0, &key.1) {
                records.push(record.as_ref().clone().into_advisory(&key.0, &key.1));
            }
        }
        Some(records)
    }
}

/// querybatch の照会 1 件の結果。続きがある版は個別照会で全ページを読む。
#[derive(Debug, Deserialize)]
struct OsvBatchResult {
    #[serde(default)]
    vulns: Vec<RecordId>,
    #[serde(default)]
    next_page_token: Option<String>,
}

impl OsvBatchResult {
    /// 記録が無いと確定したか。続きのページがあれば確定しない
    fn is_clear(&self) -> bool {
        self.vulns.is_empty() && self.next_page_token.as_deref().is_none_or(str::is_empty)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct OsvVuln {
    #[serde(default)]
    modified: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    aliases: serde_json::Value,
    #[serde(default)]
    severity: serde_json::Value,
    #[serde(default)]
    affected: serde_json::Value,
    #[serde(default)]
    database_specific: serde_json::Value,
    #[serde(default)]
    withdrawn: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct OsvResponse {
    #[serde(default)]
    vulns: Vec<OsvVuln>,
    /// 続きのページがあるときのトークン (無いか空なら最後のページ)
    #[serde(default)]
    next_page_token: Option<String>,
}

impl OsvResponse {
    /// 判定に使う脆弱性の一覧にする。取り下げた記録と、RustSec の informational な記録は数えない。
    fn into_advisories(self, ecosystem: &str, name: &str) -> Vec<Advisory> {
        self.vulns
            .into_iter()
            .filter(|record| record.withdrawn.is_none() && !record.informational(ecosystem, name))
            .map(|record| record.into_advisory(ecosystem, name))
            .collect()
    }
}

impl OsvVuln {
    /// RustSec の informational な勧告 (`unmaintained`・`unsound`・`notice` など) か。
    ///
    /// RustSec は、保守の終了・健全性の問題・告知を脆弱性と分けて informational とし、
    /// OSV では affected の `database_specific.informational` に種類を入れる。修正版の無い
    /// 告知は全版に付くので、脆弱性として数えると、どの版へも更新できないうえに、候補を
    /// 1 版ずつ問い合わせることになる (#240)。同じ問題を脆弱性として登録した別の
    /// データベース (GHSA など) の記録は、別の要素として返るので、そちらで判定する。
    /// 問い合わせたパッケージの affected で判定し、一致するものが無ければ全体で判定する。
    fn informational(&self, ecosystem: &str, name: &str) -> bool {
        let entries: Vec<_> = self.affected.as_array().into_iter().flatten().collect();
        let matching: Vec<_> = entries
            .iter()
            .copied()
            .filter(|affected| Self::is_package(affected, ecosystem, name))
            .collect();
        let considered = if matching.is_empty() {
            entries
        } else {
            matching
        };
        considered.iter().any(|affected| {
            affected
                .pointer("/database_specific/informational")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|kind| !kind.trim().is_empty())
        })
    }

    fn is_package(affected: &serde_json::Value, ecosystem: &str, name: &str) -> bool {
        affected
            .pointer("/package/ecosystem")
            .and_then(serde_json::Value::as_str)
            == Some(ecosystem)
            && affected
                .pointer("/package/name")
                .and_then(serde_json::Value::as_str)
                == Some(name)
    }

    fn into_advisory(self, ecosystem: &str, name: &str) -> Advisory {
        let ratings = |value: &serde_json::Value| -> Vec<policy::RawSeverity> {
            value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| {
                    Some(policy::RawSeverity {
                        kind: value.get("type")?.as_str()?.into(),
                        score: value.get("score")?.as_str()?.into(),
                    })
                })
                .collect()
        };
        let package_ratings: Vec<_> = self
            .affected
            .as_array()
            .into_iter()
            .flatten()
            .filter(|affected| Self::is_package(affected, ecosystem, name))
            .flat_map(|affected| ratings(&affected["severity"]))
            .collect();
        let severity = if package_ratings.is_empty() {
            policy::severity(
                self.database_specific
                    .get("severity")
                    .and_then(serde_json::Value::as_str),
                &ratings(&self.severity),
            )
        } else {
            policy::severity(None, &package_ratings)
        };
        Advisory {
            id: self.id,
            aliases: self
                .aliases
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect(),
            severity,
        }
    }
}

/// 単一の脆弱性チェック結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsvCheck {
    /// 既知の脆弱性なし
    Safe,
    /// 既知の脆弱性あり (1 件以上の ID を保持)
    Vulnerable(Vec<String>),
}

enum AssessmentPolicy {
    Candidate { allow_tradeoff: bool },
    FinalLock { allow_tradeoff: bool },
}

impl OsvChecker {
    /// 新しいチェッカを構築する。
    ///
    /// 失敗時はクライアントが組み立てられなかったエラーを返す。
    pub fn new() -> Result<Self, String> {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(concat!("depup/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("failed to build OSV HTTP client: {}", e))?;
        Ok(Self {
            client: HttpClient::from_client(client),
            api_url: OSV_API_URL.into(),
            cache: Arc::new(tokio::sync::Mutex::new(AdvisoryCache::new())),
            records: Arc::default(),
            requests: Arc::new(RequestQueue::new(MAX_CONCURRENT_REQUESTS)),
            #[cfg(test)]
            mock_versions: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn mock(versions: &[(&str, Result<OsvCheck, String>)]) -> Self {
        Self::mock_advisories(
            &versions
                .iter()
                .map(|(version, answer)| {
                    (
                        *version,
                        answer.clone().map(|check| match check {
                            OsvCheck::Safe => Vec::new(),
                            OsvCheck::Vulnerable(ids) => {
                                if ids.is_empty() {
                                    vec![Advisory {
                                        id: String::new(),
                                        aliases: Vec::new(),
                                        severity: Severity::Unknown,
                                    }]
                                } else {
                                    ids.into_iter()
                                        .map(|id| Advisory {
                                            id,
                                            aliases: Vec::new(),
                                            severity: Severity::Unknown,
                                        })
                                        .collect()
                                }
                            }
                        }),
                    )
                })
                .collect::<Vec<_>>(),
        )
    }

    #[cfg(test)]
    pub(crate) fn mock_advisories(versions: &[(&str, Result<Vec<Advisory>, String>)]) -> Self {
        let mut checker = Self::new().unwrap();
        checker.mock_versions = Some(Arc::new(
            versions
                .iter()
                .map(|(v, answer)| (v.to_string(), answer.clone()))
                .collect(),
        ));
        checker
    }

    /// API の起点を手元のサーバへ向け、同時に送る要求を `slots` 件までにしたチェッカ。
    #[cfg(test)]
    fn with_api(url: &str, slots: usize) -> Self {
        let mut checker = Self::new().unwrap();
        checker.api_url = url.into();
        checker.requests = Arc::new(RequestQueue::new(slots));
        checker
    }

    /// `name @ version` が `ecosystem` 上で脆弱と判定されるかを返す。
    ///
    /// API 呼び出しに失敗した場合はエラーメッセージを返す
    /// (呼び出し側で「チェックスキップ」とするかは判断)。
    /// 同じ ID の記録が複数あっても (続きのページに同じ記録が出た場合など)、ID は 1 回だけ返す。
    pub async fn check(
        &self,
        ecosystem: &str,
        name: &str,
        version: &str,
    ) -> Result<OsvCheck, String> {
        let records = self.advisories(ecosystem, name, version).await?;
        Ok(if records.is_empty() {
            OsvCheck::Safe
        } else {
            let mut seen = HashSet::new();
            OsvCheck::Vulnerable(
                records
                    .into_iter()
                    .map(|record| record.id)
                    .filter(|id| !id.is_empty() && seen.insert(id.clone()))
                    .collect(),
            )
        })
    }

    pub(crate) async fn advisories(
        &self,
        ecosystem: &str,
        name: &str,
        version: &str,
    ) -> Result<Vec<Advisory>, String> {
        #[cfg(test)]
        if let Some(versions) = &self.mock_versions {
            return versions.get(version).cloned().unwrap_or_else(|| {
                Err(format!(
                    "unexpected OSV query: {ecosystem}/{name}@{version}"
                ))
            });
        }
        let key = lookup_key(ecosystem, name, version);
        let entry = self.cache_entry(&key).await;
        let result = entry
            .result
            .get_or_init(|| self.lookup(key.clone(), &entry))
            .await
            .clone();
        if result.is_err() {
            // 失敗は覚えない。同じ照会を待っていた呼び出しには同じ失敗を返し、次の呼び出しが問い合わせ直す
            let mut cache = self.cache.lock().await;
            if cache
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                cache.remove(&key);
            }
        }
        result
    }

    /// 後で [`Self::advisories`] で確かめる版を、先に問い合わせ始める。
    ///
    /// 結果は照会のキャッシュに入り、同時に待っている照会は /v1/querybatch にまとまる。
    /// 失敗もキャッシュに残して、最初に受け取った `advisories` に返す (OSV が不通のとき、
    /// 同じ照会をすぐに繰り返して待ちを倍にしない)。受け取った呼び出しがキャッシュから
    /// 外すので、その次の呼び出しは問い合わせ直す。終わりを待つ必要は無い。
    pub(crate) fn prefetch(
        &self,
        ecosystem: &str,
        name: &str,
        version: &str,
    ) -> tokio::task::JoinHandle<()> {
        let checker = self.clone();
        let key = lookup_key(ecosystem, name, version);
        tokio::spawn(async move {
            #[cfg(test)]
            if checker.mock_versions.is_some() {
                return;
            }
            let entry = checker.cache_entry(&key).await;
            entry
                .result
                .get_or_init(|| checker.lookup(key, &entry))
                .await;
        })
    }

    async fn cache_entry(&self, key: &LookupKey) -> Arc<AdvisoryEntry> {
        Arc::clone(self.cache.lock().await.entry(key.clone()).or_default())
    }

    /// 照会を待ち行列に積み、答えを待つ。要求の枠が空けば、そのとき積まれている照会を
    /// まとめて自分で送る (先に答えが届けば枠を待たない)。
    async fn lookup(&self, key: LookupKey, entry: &AdvisoryEntry) -> Result<Vec<Advisory>, String> {
        if let Some(mut ready) = entry.fallback.clone() {
            // 詳細を再利用できない版と、送信が中断・拒否された版は /query で確認する。
            if ready.wait_for(Option::is_some).await.is_ok() {
                let records = self.records.lock().await;
                if let Some(ids) = ready.borrow().as_deref()
                    && let Some(result) = records.resolve(&key, ids)
                {
                    return Ok(result);
                }
            }
            let _slot = self.requests.slots.acquire().await;
            return self.query(&key.0, &key.1, &key.2).await;
        }
        let (reply, mut answer) = oneshot::channel();
        self.requests.push(WaitingLookup {
            key: key.clone(),
            reply,
        });
        let reply = loop {
            let slot = tokio::select! {
                biased;
                reply = &mut answer => break reply,
                slot = self.requests.slots.acquire() => slot,
            };
            let batch = self.requests.take();
            if batch.is_empty() {
                // 自分の照会はほかの呼び出しが送った。枠を返して、その答えを待つ
                drop(slot);
                break (&mut answer).await;
            }
            self.send(batch).await;
        };
        match reply {
            Ok(Reply::Done(result)) => result,
            // 詳しく問い合わせる必要があるか、送った側が途中で止まった。自分で問い合わせる
            Ok(Reply::Query) | Err(_) => {
                let _slot = self.requests.slots.acquire().await;
                let (ecosystem, name, version) = &key;
                self.query(ecosystem, name, version).await
            }
        }
    }

    /// 待ち行列から取り出した照会を送り、それぞれに答える。
    ///
    /// 1 件なら /v1/query で詳細まで問い合わせる。2 件以上なら /v1/querybatch で送り、
    /// 記録が無いと確定した照会にだけ答えを決める。
    async fn send(&self, mut batch: Vec<WaitingLookup>) {
        if batch.len() == 1
            && let Some(lookup) = batch.pop()
        {
            let (ecosystem, name, version) = &lookup.key;
            let result = self.query(ecosystem, name, version).await;
            // 待っていた呼び出しが止まっていれば、答えは捨てる
            let _ = lookup.reply.send(Reply::Done(result));
            return;
        }
        let keys: Vec<_> = batch.iter().map(|lookup| lookup.key.clone()).collect();
        let replies: Vec<_> = match self.query_batch(&keys).await {
            Ok(results) => results
                .into_iter()
                .map(|result| {
                    if result.is_clear() {
                        Reply::Done(Ok(Vec::new()))
                    } else {
                        Reply::Query
                    }
                })
                .collect(),
            Err(BatchError::Rejected) => batch.iter().map(|_| Reply::Query).collect(),
            Err(BatchError::Failed(error)) => batch
                .iter()
                .map(|_| Reply::Done(Err(error.clone())))
                .collect(),
        };
        for (lookup, reply) in batch.into_iter().zip(replies) {
            let _ = lookup.reply.send(reply);
        }
    }

    /// 照会専用の POST は再送しても状態を変えない。ページと一括照会で再試行条件をそろえる。
    async fn post(
        &self,
        path: &str,
        body: &(impl Serialize + Sync),
    ) -> Result<reqwest::Response, String> {
        let url = format!("{}/{path}", self.api_url);
        self.client
            .get_response_with_retry(|| self.client.inner().post(&url).json(body), path, "OSV")
            .await
            .map_err(|e| format!("OSV request failed: {e}"))
    }

    /// 勧告に明記された修正版だけを表示用に返す。別のパッケージや Git の範囲は含めない。
    pub(crate) async fn reported_fixes(
        &self,
        ecosystem: &str,
        name: &str,
        version: &str,
        advisories: &[Advisory],
    ) -> BTreeMap<String, Vec<String>> {
        let Ok(current) = semver::Version::parse(version) else {
            return BTreeMap::new();
        };
        let ids = advisories.iter().map(|a| a.id.as_str()).collect();
        let records = self.records.lock().await.details_for(&ids);
        Self::collect_fixes(ecosystem, name, &current, records.iter().map(AsRef::as_ref))
    }

    // 範囲の走査・版の解析と整列はキャッシュのロックを解放してから行う。
    fn collect_fixes<'a>(
        ecosystem: &str,
        name: &str,
        current: &semver::Version,
        records: impl Iterator<Item = &'a OsvVuln>,
    ) -> BTreeMap<String, Vec<String>> {
        let mut fixes = BTreeMap::new();
        for record in records {
            let versions = record
                .affected
                .as_array()
                .into_iter()
                .flatten()
                .filter(|a| OsvVuln::is_package(a, ecosystem, name))
                .flat_map(|a| a["ranges"].as_array().into_iter().flatten())
                .filter(|range| matches!(range["type"].as_str(), Some("SEMVER" | "ECOSYSTEM")))
                .flat_map(|range| range["events"].as_array().into_iter().flatten())
                .filter_map(|event| event["fixed"].as_str())
                .filter_map(|s| semver::Version::parse(s).ok())
                .filter(|v| v.cmp_precedence(current).is_gt())
                .collect::<std::collections::BTreeSet<_>>();
            // 同じ ID の複数の記録は更新日時のキー順で、修正版を明記したものだけが上書きする。
            if !versions.is_empty() {
                fixes.insert(
                    record.id.clone(),
                    versions.into_iter().map(|v| v.to_string()).collect(),
                );
            }
        }
        fixes
    }

    /// 最初の候補を除外した後だけ、次の候補群をまとめて確認する。
    /// 一括照会が使えない場合は通常の個別照会で判定する。
    pub(crate) async fn prepare_fallbacks(&self, ecosystem: &str, name: &str, versions: &[String]) {
        #[cfg(test)]
        if self.mock_versions.is_some() {
            return;
        }
        let mut replies = Vec::new();
        // 通常照会、先読み、他の宣言が予約した版を除き、残りを候補順のまま一度に予約する。
        let keys = {
            let mut cache = self.cache.lock().await;
            let mut seen = HashSet::new();
            let keys: Vec<_> = versions
                .iter()
                .filter(|v| seen.insert(v.as_str()))
                .map(|v| lookup_key(ecosystem, name, v))
                .filter(|key| !cache.contains_key(key))
                .take(MAX_BATCH_QUERIES)
                .collect();
            if keys.len() < 2 {
                return;
            }
            for key in &keys {
                let (reply, ready) = watch::channel(None);
                replies.push(reply);
                cache.insert(
                    key.clone(),
                    Arc::new(AdvisoryEntry {
                        fallback: Some(ready),
                        ..Default::default()
                    }),
                );
            }
            keys
        };
        let _slot = self.requests.slots.acquire().await;
        let Ok(results) = self.query_batch(&keys).await else {
            return;
        };
        for (reply, result) in replies.into_iter().zip(results) {
            if result.next_page_token.as_deref().is_none_or(str::is_empty) {
                let _ = reply.send(Some(result.vulns));
            }
        }
    }

    async fn query_batch(&self, batch: &[LookupKey]) -> Result<Vec<OsvBatchResult>, BatchError> {
        let body = OsvBatchQuery {
            queries: batch.iter().map(OsvQuery::new).collect(),
        };
        let response = self
            .post("querybatch", &body)
            .await
            .map_err(BatchError::Failed)?;
        let status = response.status();
        // 1 件の不正な照会で全体を断られた可能性がある。照会ごとに問い合わせ直す
        if status == reqwest::StatusCode::BAD_REQUEST {
            return Err(BatchError::Rejected);
        }
        if !status.is_success() {
            return Err(BatchError::Failed(format!(
                "OSV returned status {}",
                status
            )));
        }
        let parsed: OsvBatchResponse = response.json().await.map_err(|error| {
            if error.is_decode() {
                BatchError::Rejected
            } else {
                BatchError::Failed(format!("OSV response parse error: {}", error))
            }
        })?;
        // 件数が合わなければ、どの照会の結果か分からない
        if parsed.results.len() != batch.len() {
            return Err(BatchError::Rejected);
        }
        Ok(parsed.results)
    }

    /// OSV.dev に `name @ version` を問い合わせ、判定に使う脆弱性の一覧を返す。
    ///
    /// 応答に続きのページ (`next_page_token`) があれば、同じ照会に `page_token` を付けて
    /// 最後のページまで読み、全ページの記録で判定する (#242)。途中のページを取れない、
    /// 前に受け取ったトークンがまた返る、[`MAX_QUERY_PAGES`] を超える、のどれかなら、
    /// 読めたページの記録は返さずに照会の失敗にする (一部の記録だけで脆弱性なしと判定しない)。
    async fn query(
        &self,
        ecosystem: &str,
        name: &str,
        version: &str,
    ) -> Result<Vec<Advisory>, String> {
        let mut advisories = Vec::new();
        let mut seen_tokens = HashSet::new();
        let mut page_token = None;
        for _ in 0..MAX_QUERY_PAGES {
            let mut page = self
                .query_page(ecosystem, name, version, page_token.as_deref())
                .await?;
            let next = page.next_page_token.take();
            {
                let mut records = self.records.lock().await;
                for record in &page.vulns {
                    records.insert_detail(record);
                }
            }
            advisories.extend(page.into_advisories(ecosystem, name));
            let Some(token) = next.filter(|token| !token.is_empty()) else {
                return Ok(advisories);
            };
            if !seen_tokens.insert(token.clone()) {
                return Err("OSV returned the same page token twice".to_string());
            }
            page_token = Some(token);
        }
        Err(format!("OSV returned more than {MAX_QUERY_PAGES} pages"))
    }

    /// /v1/query の 1 ページを取る。`page_token` が `None` なら最初のページ。
    async fn query_page(
        &self,
        ecosystem: &str,
        name: &str,
        version: &str,
        page_token: Option<&str>,
    ) -> Result<OsvResponse, String> {
        let query = OsvQuery {
            package: OsvPackageRef { name, ecosystem },
            version,
            page_token,
        };

        let response = self.post("query", &query).await?;

        if !response.status().is_success() {
            return Err(format!("OSV returned status {}", response.status()));
        }

        response
            .json()
            .await
            .map_err(|e| format!("OSV response parse error: {}", e))
    }

    /// 複数版が共存する lock では、パッケージ全体の前後の集合を比べる。
    /// 古い版に問題が残っていれば、別の版を追加しただけで「解消」と数えない。
    pub(crate) async fn assess_versions(
        &self,
        ecosystem: &str,
        name: &str,
        before: &[String],
        after: &[String],
        allow_tradeoff: bool,
    ) -> Result<Assessment, String> {
        self.assess_version_sets(
            ecosystem,
            name,
            before,
            after,
            AssessmentPolicy::Candidate { allow_tradeoff },
        )
        .await
    }

    /// 最終 lock では、実行前の版だけに問題が残る場合は更新を保持して報告する。
    pub(crate) async fn assess_lock_versions(
        &self,
        ecosystem: &str,
        name: &str,
        before: &[String],
        after: &[String],
        allow_tradeoff: bool,
    ) -> Result<Assessment, String> {
        self.assess_version_sets(
            ecosystem,
            name,
            before,
            after,
            AssessmentPolicy::FinalLock { allow_tradeoff },
        )
        .await
    }

    async fn assess_version_sets(
        &self,
        ecosystem: &str,
        name: &str,
        before: &[String],
        after: &[String],
        policy: AssessmentPolicy,
    ) -> Result<Assessment, String> {
        let (allow_tradeoff, final_lock) = match policy {
            AssessmentPolicy::Candidate { allow_tradeoff } => (allow_tradeoff, false),
            AssessmentPolicy::FinalLock { allow_tradeoff } => (allow_tradeoff, true),
        };
        let mut candidate = Vec::new();
        let mut affected_versions = Vec::new();
        for version in after {
            let records = self.advisories(ecosystem, name, version).await?;
            if !records.is_empty() {
                affected_versions.push(version.clone());
            }
            candidate.extend(records);
        }
        if candidate.is_empty() {
            return Ok(Assessment::Safe);
        }
        let mut baseline = Vec::new();
        if (allow_tradeoff || final_lock) && !before.is_empty() {
            for version in before {
                match self.advisories(ecosystem, name, version).await {
                    Ok(records) => baseline.extend(records),
                    Err(error) => {
                        return Ok(Assessment::Rejected {
                            advisories: candidate,
                            affected_versions,
                            baseline_error: Some(error),
                        });
                    }
                }
            }
            // 同じ advisory が既存版にあっても、新しく入った脆弱版にはこの例外を使わない。
            let retained = (final_lock
                && affected_versions
                    .iter()
                    .all(|version| before.contains(version)))
            .then(|| policy::retained(&baseline, &candidate))
            .flatten();
            if let Some(mut report) = retained {
                report.baseline_versions = before.to_vec();
                report.candidate_versions = after.to_vec();
                report.retained_versions = affected_versions;
                return Ok(Assessment::Tradeoff(report));
            }
            if allow_tradeoff && let Some(mut report) = policy::tradeoff(&baseline, &candidate) {
                report.baseline_versions = before.to_vec();
                report.candidate_versions = after.to_vec();
                return Ok(Assessment::Tradeoff(report));
            }
        }
        Ok(Assessment::Rejected {
            advisories: candidate,
            affected_versions,
            baseline_error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn retained_lock_exception_requires_known_unchanged_affected_versions() {
        let advisory = Advisory {
            id: "EXISTING".into(),
            aliases: vec![],
            severity: Severity::High,
        };
        let checker = OsvChecker::mock_advisories(&[
            ("1.0.0", Ok(vec![advisory.clone()])),
            ("1.1.0", Ok(vec![])),
            ("1.2.0", Ok(vec![advisory])),
            ("0.9.0", Err("baseline unavailable".into())),
            ("1.3.0", Err("candidate unavailable".into())),
        ]);
        for before in [vec![], vec!["0.9.0".into()], vec!["1.1.0".into()]] {
            assert!(matches!(
                checker
                    .assess_lock_versions(
                        "npm",
                        "example",
                        &before,
                        &["1.0.0".into(), "1.1.0".into()],
                        true
                    )
                    .await
                    .unwrap(),
                Assessment::Rejected { .. }
            ));
        }
        assert!(matches!(
            checker
                .assess_lock_versions(
                    "npm",
                    "example",
                    &["1.0.0".into()],
                    &["1.0.0".into(), "1.2.0".into()],
                    true
                )
                .await
                .unwrap(),
            Assessment::Rejected { .. }
        ));
        assert!(
            checker
                .assess_lock_versions(
                    "npm",
                    "example",
                    &["1.0.0".into()],
                    &["1.0.0".into(), "1.3.0".into()],
                    true
                )
                .await
                .is_err()
        );
        // 候補の選択では、同じ脆弱性が残るだけの更新を引き続き拒否する。
        assert!(matches!(
            checker
                .assess_versions("npm", "example", &["1.0.0".into()], &["1.2.0".into()], true)
                .await
                .unwrap(),
            Assessment::Rejected { .. }
        ));
    }

    #[test]
    fn package_severity_overrides_top_level_and_malformed_metadata_stays_unknown() {
        let parsed: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "EXAMPLE", "database_specific": {"severity": "CRITICAL"},
            "affected": [{"package": {"ecosystem": "npm", "name": "example"},
                "severity": [{"type": "CVSS_V3", "score": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:L/I:N/A:N"}]}]
        })).unwrap();
        assert_eq!(
            parsed.into_advisory("npm", "example").severity,
            Severity::Medium
        );
        let parsed: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "EXAMPLE", "aliases": {}, "severity": [{"type": 7, "score": null}],
            "database_specific": {"severity": []}
        }))
        .unwrap();
        assert_eq!(
            parsed.into_advisory("npm", "example").severity,
            Severity::Unknown
        );
    }

    #[tokio::test]
    async fn baseline_lookup_failure_never_grants_a_tradeoff() {
        let checker = OsvChecker::mock_advisories(&[
            ("1.0.0", Err("baseline unavailable".into())),
            (
                "1.1.0",
                Ok(vec![Advisory {
                    id: "NEW".into(),
                    aliases: vec![],
                    severity: Severity::Low,
                }]),
            ),
        ]);
        assert!(matches!(
            checker
                .assess_versions("npm", "example", &["1.0.0".into()], &["1.1.0".into()], true)
                .await
                .unwrap(),
            Assessment::Rejected {
                baseline_error: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn test_new_checker_succeeds() {
        let _ = OsvChecker::new().expect("HTTP client should build");
    }

    #[test]
    fn test_response_parse_empty_object() {
        // {} は脆弱性なしとして扱う
        let parsed: OsvResponse = serde_json::from_str("{}").unwrap();
        assert!(parsed.vulns.is_empty());
    }

    #[test]
    fn test_response_parse_empty_vulns_array() {
        let parsed: OsvResponse = serde_json::from_str(r#"{"vulns":[]}"#).unwrap();
        assert!(parsed.vulns.is_empty());
    }

    #[test]
    fn test_response_parse_with_vulns() {
        let json = r#"{"vulns":[{"id":"GHSA-xxxx-yyyy-zzzz"},{"id":"CVE-2024-12345"}]}"#;
        let parsed: OsvResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.vulns.len(), 2);
        assert_eq!(parsed.vulns[0].id, "GHSA-xxxx-yyyy-zzzz");
        assert_eq!(parsed.vulns[1].id, "CVE-2024-12345");
    }

    /// OSV.dev が chrono 0.4.0 に返す形 (#240): 実際の脆弱性 1 件と、全版に付く
    /// informational な勧告 1 件。取り下げた記録も混ぜる。
    const CHRONO_RESPONSE: &str = r#"{"vulns":[
        {"id":"RUSTSEC-2020-0159",
         "affected":[{"package":{"name":"chrono","ecosystem":"crates.io"},
                      "ranges":[{"type":"SEMVER","events":[{"introduced":"0.0.0-0"},{"fixed":"0.4.20"}]}],
                      "database_specific":{"categories":["memory-corruption"],"cvss":null,"informational":null}}]},
        {"id":"RUSTSEC-2026-0543",
         "database_specific":{"license":"CC0-1.0"},
         "affected":[{"package":{"name":"chrono","ecosystem":"crates.io"},
                      "ranges":[{"type":"SEMVER","events":[{"introduced":"0.0.0-0"}]}],
                      "database_specific":{"categories":[],"cvss":null,"informational":"unmaintained"}}]},
        {"id":"GHSA-withdrawn","withdrawn":"2026-01-01T00:00:00Z",
         "affected":[{"package":{"name":"chrono","ecosystem":"crates.io"}}]}
    ]}"#;

    fn advisory_ids(json: &str, ecosystem: &str, name: &str) -> Vec<String> {
        serde_json::from_str::<OsvResponse>(json)
            .unwrap()
            .into_advisories(ecosystem, name)
            .into_iter()
            .map(|advisory| advisory.id)
            .collect()
    }

    #[test]
    fn informational_and_withdrawn_records_are_not_vulnerabilities() {
        assert_eq!(
            advisory_ids(CHRONO_RESPONSE, "crates.io", "chrono"),
            ["RUSTSEC-2020-0159"]
        );
    }

    #[test]
    fn every_informational_kind_is_excluded_but_an_empty_kind_is_not() {
        for (kind, counted) in [
            ("\"unsound\"", false),
            ("\"notice\"", false),
            ("\"other-kind\"", false),
            ("\"\"", true),
            ("null", true),
        ] {
            let json = format!(
                r#"{{"vulns":[{{"id":"RUSTSEC-0000-0001","affected":[{{
                    "package":{{"name":"demo","ecosystem":"crates.io"}},
                    "database_specific":{{"informational":{kind}}}}}]}}]}}"#
            );
            assert_eq!(
                !advisory_ids(&json, "crates.io", "demo").is_empty(),
                counted,
                "informational = {kind}"
            );
        }
    }

    #[test]
    fn informational_is_judged_on_the_queried_package_entry() {
        // 別のパッケージの affected にだけ informational がある記録は、問い合わせた
        // パッケージにとっては脆弱性のまま
        let json = r#"{"vulns":[{"id":"RUSTSEC-0000-0002","affected":[
            {"package":{"name":"other","ecosystem":"crates.io"},
             "database_specific":{"informational":"unmaintained"}},
            {"package":{"name":"demo","ecosystem":"crates.io"},
             "database_specific":{"informational":null}}]}]}"#;
        assert_eq!(
            advisory_ids(json, "crates.io", "demo"),
            ["RUSTSEC-0000-0002"]
        );
        // 問い合わせたパッケージの affected が無ければ、記録全体で判定する
        assert!(advisory_ids(json, "crates.io", "absent").is_empty());
    }

    #[test]
    fn test_query_serialization_shape() {
        let mut query = OsvQuery {
            package: OsvPackageRef {
                name: "lodash",
                ecosystem: "npm",
            },
            version: "4.17.20",
            page_token: None,
        };
        let body = serde_json::to_string(&query).unwrap();
        assert!(body.contains("\"name\":\"lodash\""));
        assert!(body.contains("\"ecosystem\":\"npm\""));
        assert!(body.contains("\"version\":\"4.17.20\""));
        // 最初のページの照会には page_token を付けない
        assert!(!body.contains("page_token"));
        query.page_token = Some("next");
        let body = serde_json::to_string(&query).unwrap();
        assert!(body.contains("\"page_token\":\"next\""));
    }

    /// 受けた要求に、少し遅らせて `body` を返すサーバを立てる。宛先の URL と、受けた接続の数を返す。
    fn serve_slowly(body: &'static str) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request);
                // 応答を遅らせ、同じ版の照会が重なるようにする
                std::thread::sleep(Duration::from_millis(200));
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{address}/v1"), accepted)
    }

    /// 同じ版を同時に問い合わせても POST は 1 回にまとめ、結果を分け合う。
    /// マニフェストをまたいで依存を並列に確かめると、同じ crate の同じ版を同時に問い合わせる。
    #[tokio::test]
    async fn concurrent_lookups_of_the_same_version_share_one_request() {
        let (url, accepted) = serve_slowly(r#"{"vulns":[{"id":"TEST-1"}]}"#);
        let checker = OsvChecker::with_api(&url, MAX_CONCURRENT_REQUESTS);
        let (first, second) = tokio::join!(
            checker.advisories("crates.io", "library", "1.0.0"),
            checker.advisories("crates.io", "library", "1.0.0"),
        );
        let first = first.unwrap();
        assert_eq!(
            first
                .iter()
                .map(|advisory| advisory.id.as_str())
                .collect::<Vec<_>>(),
            ["TEST-1"]
        );
        assert_eq!(second.unwrap(), first);
        // 覚えた結果を使い、問い合わせ直さない
        checker
            .advisories("crates.io", "library", "1.0.0")
            .await
            .unwrap();
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// 失敗した照会は覚えず、次の呼び出しが問い合わせ直す。
    #[tokio::test]
    async fn a_failed_lookup_is_retried_by_the_next_call() {
        let (base, handle) = crate::test_support::http::serve_responses(vec![
            ("POST /v1/query ", "429 Too Many Requests\r\n", ""),
            ("POST /v1/query ", "503 Service Unavailable\r\n", ""),
            ("POST /v1/query ", "503 Service Unavailable\r\n", ""),
            ("POST /v1/query ", "503 Service Unavailable\r\n", ""),
            ("POST /v1/query ", "200 OK\r\n", r#"{"vulns":[]}"#),
        ]);
        let checker = OsvChecker::with_api(&format!("{base}/v1"), MAX_CONCURRENT_REQUESTS);
        let error = checker
            .advisories("crates.io", "library", "1.0.0")
            .await
            .unwrap_err();
        assert!(error.contains("503"), "{error}");
        assert!(
            checker
                .advisories("crates.io", "library", "1.0.0")
                .await
                .unwrap()
                .is_empty()
        );
        handle.join().unwrap();
    }

    /// 受けた要求の記録 (「パス 版,版,...」の形)
    type RequestLog = Arc<std::sync::Mutex<Vec<String>>>;

    impl OsvChecker {
        /// 監査のテストでも本番と同じ送信枠と待ち行列を使う。
        pub(crate) fn mock_server<F>(delay: Duration, respond: F) -> (Self, RequestLog)
        where
            F: Fn(&str, &serde_json::Value) -> (&'static str, String) + Send + Sync + 'static,
        {
            let (url, log) = serve_osv_after(delay, respond);
            (Self::with_api(&url, MAX_CONCURRENT_REQUESTS), log)
        }
    }

    /// 受けた要求を記録し、`respond` が返す (ステータス行, 本文) を少し遅らせて返すサーバを
    /// 立てる。API の起点と記録を返す。接続ごとにスレッドを分けるので、並列の要求も受ける。
    fn serve_osv<F>(respond: F) -> (String, RequestLog)
    where
        F: Fn(&str, &serde_json::Value) -> (&'static str, String) + Send + Sync + 'static,
    {
        serve_osv_after(Duration::from_millis(100), respond)
    }

    /// [`serve_osv`] と同じサーバで、応答を `delay` だけ遅らせる。
    fn serve_osv_after<F>(delay: Duration, respond: F) -> (String, RequestLog)
    where
        F: Fn(&str, &serde_json::Value) -> (&'static str, String) + Send + Sync + 'static,
    {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let log = RequestLog::default();
        let requests = Arc::clone(&log);
        let respond = Arc::new(respond);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let requests = Arc::clone(&requests);
                let respond = Arc::clone(&respond);
                std::thread::spawn(move || {
                    let Some((path, body)) = read_request(&mut stream) else {
                        return;
                    };
                    let queries = body["queries"]
                        .as_array()
                        .map_or_else(|| vec![body.clone()], Clone::clone);
                    let versions: Vec<_> = queries
                        .iter()
                        .filter_map(|query| query["version"].as_str())
                        .collect();
                    // 続きのページの要求は、付いていたトークンも記録する
                    let page = body["page_token"]
                        .as_str()
                        .map(|token| format!(" page={token}"))
                        .unwrap_or_default();
                    requests
                        .lock()
                        .unwrap()
                        .push(format!("{path} {}{page}", versions.join(",")));
                    // 応答を遅らせ、ほかの照会が待ち行列に積まれるようにする
                    std::thread::sleep(delay);
                    let (status, text) = respond(&path, &body);
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                });
            }
        });
        (format!("http://{address}/v1"), log)
    }

    /// HTTP の要求を本文まで読み、パスと本文の JSON を返す。
    fn read_request(stream: &mut std::net::TcpStream) -> Option<(String, serde_json::Value)> {
        use std::io::Read;
        let mut data = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            let read = stream.read(&mut buffer).ok()?;
            if read == 0 {
                return None;
            }
            data.extend_from_slice(&buffer[..read]);
            let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&data[..end]).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let start = end + 4;
            if data.len() < start + length {
                continue;
            }
            let path = head.split_whitespace().nth(1)?.to_string();
            let body = serde_json::from_slice(&data[start..start + length])
                .unwrap_or(serde_json::Value::Null);
            return Some((path, body));
        }
    }

    #[tokio::test]
    async fn prefetch_and_checks_share_the_osv_package_name() {
        let (url, log) = serve_osv_after(Duration::ZERO, |_, body| {
            let package = &body["package"];
            let matched = matches!(
                (package["ecosystem"].as_str(), package["name"].as_str()),
                (Some("Packagist"), Some("guzzlehttp/guzzle"))
                    | (Some("Maven"), Some("org.gradle:gradle-core"))
                    | (Some("Maven"), Some("org.example:Lib"))
            );
            let response = if matched {
                r#"{"vulns":[{"id":"TEST-1"}]}"#
            } else {
                "{}"
            };
            ("200 OK", response.into())
        });
        let checker = OsvChecker::with_api(&url, 1);
        for (ecosystem, name, version, canonical) in [
            (
                "Packagist",
                "Guzzlehttp/Guzzle",
                "6.5.8",
                "guzzlehttp/guzzle",
            ),
            ("Maven", "gradle:wrapper", "7.4.2", "org.gradle:gradle-core"),
            ("Maven", "org.example:Lib", "1.2.3", "org.example:Lib"),
        ] {
            checker.prefetch(ecosystem, name, version).await.unwrap();
            let rejected = checker
                .assess_versions(ecosystem, name, &[], &[version.into()], false)
                .await
                .unwrap();
            assert!(matches!(rejected, Assessment::Rejected { .. }), "{name}");
            assert_eq!(
                checker.check(ecosystem, canonical, version).await.unwrap(),
                OsvCheck::Vulnerable(vec!["TEST-1".into()])
            );
        }
        assert_eq!(log.lock().unwrap().len(), 3);
    }

    /// querybatch の照会ごとに `result` の答えを並べた応答
    fn batch_response(
        body: &serde_json::Value,
        result: impl Fn(&str) -> serde_json::Value,
    ) -> String {
        let results: Vec<_> = body["queries"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|query| result(query["version"].as_str().unwrap_or_default()))
            .collect();
        serde_json::json!({ "results": results }).to_string()
    }

    fn ids(result: Result<Vec<Advisory>, String>) -> Vec<String> {
        result
            .unwrap()
            .into_iter()
            .map(|advisory| advisory.id)
            .collect()
    }

    /// 枠が埋まっている間に積まれた照会は、枠が空いたら 1 回の querybatch で送る。
    /// 記録がある版と続きのページがある版だけを、/v1/query で詳しく問い合わせる。
    #[tokio::test]
    async fn lookups_waiting_for_a_slot_are_sent_together_in_one_querybatch() {
        let (url, log) = serve_osv(|path, body| match path {
            "/v1/query" if body["version"] == "1.2.0" => {
                ("200 OK", r#"{"vulns":[{"id":"TEST-1"}]}"#.into())
            }
            "/v1/query" => ("200 OK", "{}".into()),
            "/v1/querybatch" => (
                "200 OK",
                batch_response(body, |version| match version {
                    "1.2.0" => serde_json::json!({
                        "vulns": [{"id": "TEST-1", "modified": "2026-01-01T00:00:00Z"}]
                    }),
                    "1.3.0" => serde_json::json!({ "next_page_token": "next" }),
                    _ => serde_json::json!({}),
                }),
            ),
            _ => ("404 Not Found", String::new()),
        });
        let checker = OsvChecker::with_api(&url, 1);
        let (first, second, third, fourth) = tokio::join!(
            checker.advisories("crates.io", "library", "1.0.0"),
            checker.advisories("crates.io", "library", "1.1.0"),
            checker.advisories("crates.io", "library", "1.2.0"),
            checker.advisories("crates.io", "library", "1.3.0"),
        );
        assert!(ids(first).is_empty());
        assert!(ids(second).is_empty());
        assert_eq!(ids(third), ["TEST-1"]);
        assert!(ids(fourth).is_empty());
        let mut requests = log.lock().unwrap().clone();
        requests[2..].sort();
        assert_eq!(
            requests,
            [
                "/v1/query 1.0.0",
                "/v1/querybatch 1.1.0,1.2.0,1.3.0",
                "/v1/query 1.2.0",
                "/v1/query 1.3.0",
            ]
        );
    }

    /// querybatch を断られた (1 件の不正で全体が断られた可能性がある) か、応答を照会と
    /// 対応づけられない場合は、照会ごとに /v1/query で問い合わせ直す。
    #[tokio::test]
    async fn an_unusable_querybatch_falls_back_to_one_query_per_version() {
        for (status, body) in [
            ("400 Bad Request", "{}"),
            ("200 OK", r#"{"results":[{}]}"#),
            ("200 OK", "not json"),
        ] {
            let (url, log) = serve_osv(move |path, query| match path {
                "/v1/query" if query["version"] == "1.1.0" => {
                    ("200 OK", r#"{"vulns":[{"id":"TEST-2"}]}"#.into())
                }
                "/v1/query" => ("200 OK", "{}".into()),
                "/v1/querybatch" => (status, body.into()),
                _ => ("404 Not Found", String::new()),
            });
            let checker = OsvChecker::with_api(&url, 1);
            let (first, second, third) = tokio::join!(
                checker.advisories("crates.io", "library", "1.0.0"),
                checker.advisories("crates.io", "library", "1.1.0"),
                checker.advisories("crates.io", "library", "1.2.0"),
            );
            assert!(ids(first).is_empty(), "{status} {body}");
            assert_eq!(ids(second), ["TEST-2"], "{status} {body}");
            assert!(ids(third).is_empty(), "{status} {body}");
            let mut requests = log.lock().unwrap().clone();
            requests[2..].sort();
            assert_eq!(
                requests,
                [
                    "/v1/query 1.0.0",
                    "/v1/querybatch 1.1.0,1.2.0",
                    "/v1/query 1.1.0",
                    "/v1/query 1.2.0",
                ],
                "{status} {body}"
            );
        }
    }

    /// サーバの障害で querybatch が失敗したら、まとめた照会すべてを同じエラーで失敗にする
    /// (照会ごとに問い合わせ直して待ちを重ねない)。失敗は覚えないので、次の呼び出しは問い合わせ直す。
    #[tokio::test]
    async fn a_failed_querybatch_fails_every_lookup_in_it_until_asked_again() {
        let (url, log) = serve_osv(|path, _| match path {
            "/v1/query" => ("200 OK", "{}".into()),
            "/v1/querybatch" => ("503 Service Unavailable", String::new()),
            _ => ("404 Not Found", String::new()),
        });
        let checker = OsvChecker::with_api(&url, 1);
        let (first, second, third) = tokio::join!(
            checker.advisories("crates.io", "library", "1.0.0"),
            checker.advisories("crates.io", "library", "1.1.0"),
            checker.advisories("crates.io", "library", "1.2.0"),
        );
        assert!(ids(first).is_empty());
        for error in [second.unwrap_err(), third.unwrap_err()] {
            assert_eq!(error, "OSV returned status 503 Service Unavailable");
        }
        assert!(ids(checker.advisories("crates.io", "library", "1.1.0").await).is_empty());
        assert_eq!(
            *log.lock().unwrap(),
            [
                "/v1/query 1.0.0",
                "/v1/querybatch 1.1.0,1.2.0",
                "/v1/querybatch 1.1.0,1.2.0",
                "/v1/querybatch 1.1.0,1.2.0",
                "/v1/querybatch 1.1.0,1.2.0",
                "/v1/query 1.1.0",
            ]
        );
    }

    #[tokio::test]
    async fn ten_members_share_one_batch_of_twenty_osv_fallbacks() {
        let (url, log) = serve_osv_after(Duration::ZERO, |path, body| match path {
            "/v1/query" if body["version"] == "1.0.21" => {
                ("200 OK", r#"{"vulns":[{"id":"HEAD"}]}"#.into())
            }
            "/v1/querybatch" => ("200 OK", batch_response(body, |_| serde_json::json!({}))),
            _ => ("400 Bad Request", String::new()),
        });
        let checker = OsvChecker::with_api(&url, MAX_CONCURRENT_REQUESTS);
        let versions: Vec<_> = (1..=20).rev().map(|i| format!("1.0.{i}")).collect();
        futures::future::join_all((0..10).map(|_| async {
            assert_eq!(
                ids(checker.advisories("npm", "lib", "1.0.21").await),
                ["HEAD"]
            );
            checker.prepare_fallbacks("npm", "lib", &versions).await;
            assert!(ids(checker.advisories("npm", "lib", "1.0.20").await).is_empty());
        }))
        .await;
        assert_eq!(
            *log.lock().unwrap(),
            [
                "/v1/query 1.0.21".to_owned(),
                format!("/v1/querybatch {}", versions.join(","))
            ]
        );
    }

    #[tokio::test]
    async fn osv_fallbacks_use_normalized_names_and_skip_cached_and_duplicate_versions() {
        for (ecosystem, name, canonical) in [
            ("Packagist", "GuzzleHttp/Guzzle", "guzzlehttp/guzzle"),
            ("Maven", "gradle:wrapper", "org.gradle:gradle-core"),
        ] {
            let (url, log) = serve_osv_after(Duration::ZERO, move |path, body| match path {
                "/v1/query" if body["version"] == "4" => ("200 OK", "{}".into()),
                "/v1/querybatch"
                    if body["queries"].as_array().unwrap().iter().all(|query| {
                        query["package"]["name"] == canonical
                            && query["package"]["ecosystem"] == ecosystem
                    }) =>
                {
                    ("200 OK", batch_response(body, |_| serde_json::json!({})))
                }
                _ => ("400 Bad Request", String::new()),
            });
            let checker = OsvChecker::with_api(&url, 1);
            checker.prefetch(ecosystem, canonical, "4").await.unwrap();
            checker
                .prepare_fallbacks(
                    ecosystem,
                    name,
                    &["3".into(), "4".into(), "3".into(), "2".into()],
                )
                .await;
            checker
                .prepare_fallbacks(ecosystem, canonical, &["2".into(), "3".into()])
                .await;
            for version in ["2", "3", "4"] {
                assert!(ids(checker.advisories(ecosystem, canonical, version).await).is_empty());
            }
            assert_eq!(*log.lock().unwrap(), ["/v1/query 4", "/v1/querybatch 3,2"]);
        }
    }

    #[tokio::test]
    async fn osv_fallbacks_share_in_flight_lookups_in_both_directions() {
        let (url, log) = serve_osv_after(Duration::ZERO, |path, body| match path {
            "/v1/query" if body["version"] == "4" => ("200 OK", "{}".into()),
            "/v1/querybatch" => ("200 OK", batch_response(body, |_| serde_json::json!({}))),
            _ => ("400 Bad Request", String::new()),
        });
        let checker = OsvChecker::with_api(&url, 1);
        let versions = ["4".into(), "3".into(), "2".into()];
        let (first, (), last) = tokio::join!(
            biased;
            checker.advisories("npm", "lib", "4"),
            checker.prepare_fallbacks("npm", "lib", &versions),
            checker.advisories("npm", "lib", "3"),
        );
        assert!(ids(first).is_empty());
        assert!(ids(last).is_empty());
        assert_eq!(*log.lock().unwrap(), ["/v1/query 4", "/v1/querybatch 3,2"]);
    }

    #[tokio::test]
    async fn rejected_osv_fallbacks_still_retry_failed_detail_queries() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let (url, log) = serve_osv_after(Duration::ZERO, move |path, _| match path {
            "/v1/querybatch" => ("400 Bad Request", String::new()),
            _ if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => {
                ("400 Bad Request", String::new())
            }
            _ => ("200 OK", r#"{"vulns":[{"id":"SECOND"}]}"#.into()),
        });
        let checker = OsvChecker::with_api(&url, 1);
        checker
            .prepare_fallbacks("npm", "lib", &["2".into(), "1".into()])
            .await;
        assert!(checker.advisories("npm", "lib", "2").await.is_err());
        assert_eq!(ids(checker.advisories("npm", "lib", "2").await), ["SECOND"]);
        assert_eq!(
            *log.lock().unwrap(),
            ["/v1/querybatch 2,1", "/v1/query 2", "/v1/query 2"]
        );
    }

    /// 待ち行列が上限より長ければ、上限の件数ずつ querybatch で送り、残りは次の枠で送る。
    #[tokio::test]
    async fn fallbacks_reuse_only_matching_revisions_and_complete_pages() {
        let (url, log) = serve_osv(|path, _| {
            match path {
            "/v1/querybatch" => ("200 OK", r#"{"results":[{"vulns":[{"id":"A","modified":"1"},{"id":"B","modified":"2"}]}, {}, {"vulns":[{"id":"A","modified":"2"}]}, {"next_page_token":"more"}]}"#.into()),
            _ => ("200 OK",r#"{"vulns":[{"id":"A","modified":"1"},{"id":"B","modified":"2","withdrawn":"yesterday"}]}"#.into()),
        }
        });
        let checker = OsvChecker::with_api(&url, 1);
        assert_eq!(ids(checker.advisories("PyPI", "demo", "5").await), ["A"]);
        checker
            .prepare_fallbacks(
                "PyPI",
                "demo",
                &["4".into(), "3".into(), "2".into(), "1".into()],
            )
            .await;
        assert_eq!(ids(checker.advisories("PyPI", "demo", "4").await), ["A"]);
        assert!(ids(checker.advisories("PyPI", "demo", "3").await).is_empty());
        assert_eq!(log.lock().unwrap().len(), 2);
        for v in ["2", "1"] {
            assert_eq!(ids(checker.advisories("PyPI", "demo", v).await), ["A"]);
        }
        assert_eq!(log.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn a_long_queue_is_sent_in_querybatches_of_at_most_the_limit() {
        let (url, log) = serve_osv(|path, body| match path {
            "/v1/query" => ("200 OK", "{}".into()),
            "/v1/querybatch" => ("200 OK", batch_response(body, |_| serde_json::json!({}))),
            _ => ("404 Not Found", String::new()),
        });
        let checker = OsvChecker::with_api(&url, 1);
        let versions: Vec<_> = (0..MAX_BATCH_QUERIES + 2)
            .map(|patch| format!("1.0.{patch}"))
            .collect();
        let results = futures::future::join_all(
            versions
                .iter()
                .map(|version| checker.advisories("crates.io", "library", version)),
        )
        .await;
        assert!(results.into_iter().all(|result| ids(result).is_empty()));
        // 枠を持つ 1 件目は /v1/query、待っていた照会は上限の件数の querybatch、残りの 1 件は
        // 次の枠の /v1/query で送る (待ち行列に積まれる順は決まらない)
        let requests: Vec<_> = log
            .lock()
            .unwrap()
            .iter()
            .map(|request| {
                let (path, versions) = request.split_once(' ').unwrap();
                (
                    path.to_string(),
                    versions.split(',').map(str::to_string).collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            requests
                .iter()
                .map(|(path, versions)| (path.as_str(), versions.len()))
                .collect::<Vec<_>>(),
            [
                ("/v1/query", 1),
                ("/v1/querybatch", MAX_BATCH_QUERIES),
                ("/v1/query", 1),
            ]
        );
        // どの版も 1 回ずつ送る
        let mut sent: Vec<_> = requests
            .into_iter()
            .flat_map(|(_, versions)| versions)
            .collect();
        sent.sort();
        let mut expected = versions;
        expected.sort();
        assert_eq!(sent, expected);
    }

    /// まとめて送った呼び出しが途中で止まっても、取り出された照会を待つ呼び出しは
    /// 自分で問い合わせ直して終わる。
    #[tokio::test]
    async fn lookups_taken_by_a_cancelled_sender_are_asked_again() {
        let (url, log) = serve_osv_after(Duration::from_millis(300), |path, body| match path {
            "/v1/query" if body["version"] == "1.2.0" => {
                ("200 OK", r#"{"vulns":[{"id":"TEST-4"}]}"#.into())
            }
            "/v1/query" => ("200 OK", "{}".into()),
            "/v1/querybatch" => ("200 OK", batch_response(body, |_| serde_json::json!({}))),
            _ => ("404 Not Found", String::new()),
        });
        let checker = OsvChecker::with_api(&url, 1);
        let wait_for = |request: &'static str| {
            let log = Arc::clone(&log);
            async move {
                while !log
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|logged| logged.starts_with(request))
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };
        // 1 件目が枠を持つ間に、まとめて送る役の呼び出しを先に待たせる
        let first = tokio::spawn({
            let checker = checker.clone();
            async move { checker.advisories("crates.io", "library", "1.0.0").await }
        });
        wait_for("/v1/query 1.0.0").await;
        let sender = tokio::spawn({
            let checker = checker.clone();
            async move { checker.advisories("crates.io", "library", "1.1.0").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let ((second, third), ()) = tokio::join!(
            async {
                tokio::join!(
                    checker.advisories("crates.io", "library", "1.2.0"),
                    checker.advisories("crates.io", "library", "1.3.0"),
                )
            },
            async {
                wait_for("/v1/querybatch").await;
                sender.abort();
            },
        );
        assert!(ids(first.await.unwrap()).is_empty());
        assert!(sender.await.unwrap_err().is_cancelled());
        assert_eq!(ids(second), ["TEST-4"]);
        assert!(ids(third).is_empty());
        let mut requests = log.lock().unwrap().clone();
        requests[2..].sort();
        assert_eq!(
            requests,
            [
                "/v1/query 1.0.0",
                "/v1/querybatch 1.1.0,1.2.0,1.3.0",
                "/v1/query 1.2.0",
                "/v1/query 1.3.0",
            ]
        );
    }

    /// 同じ版を先読みと複数の呼び出しが待っていて照会が失敗したら、要求は 1 回で、全員が同じ
    /// 失敗を受け取る。次の呼び出しだけが問い合わせ直す。
    #[tokio::test]
    async fn everyone_waiting_on_a_failed_lookup_gets_the_same_failure() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let (url, log) = serve_osv(move |_, _| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 4 {
                ("503 Service Unavailable", String::new())
            } else {
                ("200 OK", "{}".into())
            }
        });
        let checker = OsvChecker::with_api(&url, MAX_CONCURRENT_REQUESTS);
        let prefetch = checker.prefetch("crates.io", "library", "1.0.0");
        let (first, second) = tokio::join!(
            checker.advisories("crates.io", "library", "1.0.0"),
            checker.advisories("crates.io", "library", "1.0.0"),
        );
        prefetch.await.unwrap();
        for error in [first.unwrap_err(), second.unwrap_err()] {
            assert_eq!(error, "OSV returned status 503 Service Unavailable");
        }
        assert_eq!(log.lock().unwrap().len(), 4);
        assert!(ids(checker.advisories("crates.io", "library", "1.0.0").await).is_empty());
        assert_eq!(log.lock().unwrap().len(), 5);
    }

    /// 先に問い合わせ始めた版は、後の `advisories` が問い合わせ直さずに結果を使う。
    #[tokio::test]
    async fn a_prefetched_result_is_used_without_asking_again() {
        let (url, log) = serve_osv(|_, _| ("200 OK", r#"{"vulns":[{"id":"TEST-3"}]}"#.into()));
        let checker = OsvChecker::with_api(&url, MAX_CONCURRENT_REQUESTS);
        checker
            .prefetch("crates.io", "library", "1.0.0")
            .await
            .unwrap();
        assert_eq!(
            ids(checker.advisories("crates.io", "library", "1.0.0").await),
            ["TEST-3"]
        );
        assert_eq!(*log.lock().unwrap(), ["/v1/query 1.0.0"]);
    }

    /// 先に問い合わせ始めた照会の失敗は、最初に受け取った `advisories` に問い合わせ直さずに返す
    /// (OSV が不通のとき待ちを倍にしない)。その次の呼び出しは問い合わせ直す。
    #[tokio::test]
    async fn a_prefetched_failure_is_returned_once_then_asked_again() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let (url, log) = serve_osv(move |_, _| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 4 {
                ("503 Service Unavailable", String::new())
            } else {
                ("200 OK", "{}".into())
            }
        });
        let checker = OsvChecker::with_api(&url, MAX_CONCURRENT_REQUESTS);
        checker
            .prefetch("crates.io", "library", "1.0.0")
            .await
            .unwrap();
        let error = checker
            .advisories("crates.io", "library", "1.0.0")
            .await
            .unwrap_err();
        assert_eq!(error, "OSV returned status 503 Service Unavailable");
        assert_eq!(log.lock().unwrap().len(), 4);
        assert!(ids(checker.advisories("crates.io", "library", "1.0.0").await).is_empty());
        assert_eq!(log.lock().unwrap().len(), 5);
    }

    /// /v1/query の応答に続きのページがあれば、同じ照会に page_token を付けて最後のページまで
    /// 読み、全ページの記録で判定する。1 ページ目が記録の無いトークンだけでも続きを読み、
    /// 空のトークンは最後のページとみなす (#242)。
    #[tokio::test]
    async fn every_page_of_a_query_is_read() {
        let (url, log) = serve_osv(|_, body| {
            // 最初のページの要求には page_token のキーそのものを付けない
            let text = match body.get("page_token") {
                None => r#"{"next_page_token":"page-2"}"#,
                Some(token) if token == "page-2" => {
                    r#"{"vulns":[{"id":"TEST-1"}],"next_page_token":"page-3"}"#
                }
                Some(token) if token == "page-3" => {
                    r#"{"vulns":[{"id":"TEST-2"}],"next_page_token":""}"#
                }
                Some(_) => return ("400 Bad Request", String::new()),
            };
            ("200 OK", text.into())
        });
        let checker = OsvChecker::with_api(&url, MAX_CONCURRENT_REQUESTS);
        assert_eq!(
            ids(checker.advisories("crates.io", "library", "1.0.0").await),
            ["TEST-1", "TEST-2"]
        );
        assert_eq!(
            *log.lock().unwrap(),
            [
                "/v1/query 1.0.0",
                "/v1/query 1.0.0 page=page-2",
                "/v1/query 1.0.0 page=page-3",
            ]
        );
    }

    /// 途中のページを取れなければ、読めたページの記録を返さずに照会の失敗にする。失敗は
    /// 覚えないので、次の呼び出しは 1 ページ目から問い合わせ直す。
    #[tokio::test]
    async fn a_failed_page_fails_the_query_until_asked_again() {
        let (url, log) = serve_osv(|_, body| match body["page_token"].as_str() {
            None => (
                "200 OK",
                r#"{"vulns":[{"id":"TEST-1"}],"next_page_token":"page-2"}"#.into(),
            ),
            Some(_) => ("503 Service Unavailable", String::new()),
        });
        let checker = OsvChecker::with_api(&url, MAX_CONCURRENT_REQUESTS);
        for _ in 0..2 {
            let error = checker
                .advisories("crates.io", "library", "1.0.0")
                .await
                .unwrap_err();
            assert_eq!(error, "OSV returned status 503 Service Unavailable");
        }
        assert_eq!(
            *log.lock().unwrap(),
            [
                "/v1/query 1.0.0",
                "/v1/query 1.0.0 page=page-2",
                "/v1/query 1.0.0 page=page-2",
                "/v1/query 1.0.0 page=page-2",
                "/v1/query 1.0.0 page=page-2",
                "/v1/query 1.0.0",
                "/v1/query 1.0.0 page=page-2",
                "/v1/query 1.0.0 page=page-2",
                "/v1/query 1.0.0 page=page-2",
                "/v1/query 1.0.0 page=page-2",
            ]
        );
    }

    /// 前に受け取ったトークンがまた返れば、読み終わらないので照会の失敗にする。
    #[tokio::test]
    async fn a_repeated_page_token_fails_the_query() {
        let (url, log) = serve_osv(|_, body| {
            let text = match body["page_token"].as_str() {
                None => r#"{"vulns":[{"id":"TEST-1"}],"next_page_token":"page-2"}"#,
                Some("page-2") => r#"{"vulns":[{"id":"TEST-2"}],"next_page_token":"page-3"}"#,
                Some(_) => r#"{"vulns":[{"id":"TEST-3"}],"next_page_token":"page-2"}"#,
            };
            ("200 OK", text.into())
        });
        let checker = OsvChecker::with_api(&url, MAX_CONCURRENT_REQUESTS);
        let error = checker
            .advisories("crates.io", "library", "1.0.0")
            .await
            .unwrap_err();
        assert_eq!(error, "OSV returned the same page token twice");
        assert_eq!(
            *log.lock().unwrap(),
            [
                "/v1/query 1.0.0",
                "/v1/query 1.0.0 page=page-2",
                "/v1/query 1.0.0 page=page-3",
            ]
        );
    }

    /// 続きのページは [`MAX_QUERY_PAGES`] ページ目まで読む。そのページで終われば成功し、
    /// まだ続きがあれば、それ以上は送らずに照会の失敗にする。
    #[tokio::test]
    async fn a_query_reads_at_most_the_page_limit() {
        for (last_token, expected) in [
            ("", Ok(vec!["TEST-LAST".to_string()])),
            (
                "more",
                Err(format!("OSV returned more than {MAX_QUERY_PAGES} pages")),
            ),
        ] {
            let (url, log) = serve_osv_after(Duration::ZERO, move |_, body| {
                let page = body["page_token"]
                    .as_str()
                    .map_or(1, |token| token.parse::<usize>().unwrap());
                let text = if page < MAX_QUERY_PAGES {
                    format!(r#"{{"next_page_token":"{}"}}"#, page + 1)
                } else {
                    format!(
                        r#"{{"vulns":[{{"id":"TEST-LAST"}}],"next_page_token":"{last_token}"}}"#
                    )
                };
                ("200 OK", text)
            });
            let checker = OsvChecker::with_api(&url, MAX_CONCURRENT_REQUESTS);
            let result = checker.advisories("crates.io", "library", "1.0.0").await;
            assert_eq!(
                result.map(|records| records.into_iter().map(|record| record.id).collect()),
                expected
            );
            assert_eq!(log.lock().unwrap().len(), MAX_QUERY_PAGES);
        }
    }

    #[tokio::test]
    async fn reported_fixes_keep_the_last_nonempty_revision_in_modified_key_order() {
        let (url, _) = serve_osv_after(Duration::ZERO, |_, body| {
            // 更新日時順とは逆に受け取る。後の空の結果や取り下げは上書きしない。
            let text = match body["page_token"].as_str() {
                None => {
                    r#"{"next_page_token":"next","vulns":[
                    {"id":"A","modified":"2026-01-02","affected":[
                        {"package":{"ecosystem":"npm","name":"lib"},"ranges":[
                            {"type":"SEMVER","events":[{"fixed":"1.10.0"},{"fixed":"1.0.0"}]},
                            {"type":"ECOSYSTEM","events":[{"fixed":"1.9.0"},{"fixed":"1.10.0"}]},
                            {"type":"GIT","events":[{"fixed":"2.0.0"}]}]},
                        {"package":{"ecosystem":"npm","name":"other"},"ranges":[
                            {"type":"SEMVER","events":[{"fixed":"3.0.0"}]}]}]},
                    {"id":"A","modified":"2026-01-03","affected":[]},
                    {"id":"B","modified":"2026-01-01","affected":[]}
                ]}"#
                }
                Some(_) => {
                    r#"{"vulns":[
                    {"id":"A","modified":"2026-01-01","affected":[
                        {"package":{"ecosystem":"npm","name":"lib"},"ranges":[
                            {"type":"SEMVER","events":[{"fixed":"1.1.0"}]}]}]},
                    {"id":"A","modified":"2026-01-04","withdrawn":"2026-01-05","affected":[
                        {"package":{"ecosystem":"npm","name":"lib"},"ranges":[
                            {"type":"SEMVER","events":[{"fixed":"4.0.0"}]}]}]},
                    {"id":"C","modified":"2026-01-01","affected":[
                        {"package":{"ecosystem":"npm","name":"lib"},"ranges":[
                            {"type":"SEMVER","events":[{"fixed":"5.0.0"}]}]}]}
                ]}"#
                }
            };
            ("200 OK", text.into())
        });
        let checker = OsvChecker::with_api(&url, 1);
        let mut advisories = checker.advisories("npm", "lib", "1.0.0").await.unwrap();
        // C の詳細はキャッシュにあるが、この所見の対象には含めない。
        advisories.retain(|a| a.id != "C");
        let fixes = checker
            .reported_fixes("npm", "lib", "1.0.0", &advisories)
            .await;
        assert_eq!(fixes.len(), 1);
        assert_eq!(fixes["A"], ["1.9.0", "1.10.0"]);
        let other = checker
            .reported_fixes("npm", "other", "1.0.0", &advisories)
            .await;
        assert_eq!(other["A"], ["3.0.0"]);
    }

    /// 1 所見に 1 勧告。各方式でロックを取得した直後から解放直前までの 500 回の合計を測る。
    #[tokio::test]
    #[ignore = "ロック保持時間の計測用"]
    async fn measure_reported_fixes_lock_time() {
        use std::time::Instant;
        use tokio::sync::Mutex;

        let current = semver::Version::new(1, 0, 0);
        let mut record: OsvVuln = serde_json::from_str(
            r#"{"modified":"2026-01-01","affected":[
                {"package":{"ecosystem":"npm","name":"lib"},"ranges":[
                    {"type":"SEMVER","events":[{"fixed":"1.1.0"}]}]}]}"#,
        )
        .unwrap();
        for size in [100, 1_000, 10_000] {
            let mut flat = HashMap::new();
            let mut indexed = RecordCache::default();
            for i in 0..size {
                record.id = format!("TEST-{i}");
                indexed.insert_detail(&record);
                let key = RecordId {
                    id: record.id.clone(),
                    modified: record.modified.clone(),
                };
                flat.insert(
                    key,
                    Arc::clone(&indexed.details[&record.id][&record.modified]),
                );
            }
            let flat = Mutex::new(flat);
            let indexed = Mutex::new(indexed);
            let mut full_time = Duration::ZERO;
            let mut indexed_time = Duration::ZERO;
            let mut selected = 0;
            for i in 0..500 {
                let id = format!("TEST-{}", i % size);
                let cache = flat.lock().await;
                let start = Instant::now();
                let matching = cache.iter().filter_map(|(key, record)| {
                    (key.id == id && record.withdrawn.is_none()).then_some(record.as_ref())
                });
                let expected = OsvChecker::collect_fixes("npm", "lib", &current, matching);
                full_time += start.elapsed();
                drop(cache);

                let ids = HashSet::from([id.as_str()]);
                let cache = indexed.lock().await;
                let start = Instant::now();
                let records = cache.details_for(&ids);
                indexed_time += start.elapsed();
                drop(cache);
                selected += records.len();
                let fixes = OsvChecker::collect_fixes(
                    "npm",
                    "lib",
                    &current,
                    records.iter().map(AsRef::as_ref),
                );
                assert_eq!(fixes, expected);
            }
            assert_eq!(selected, 500);
            println!(
                "records={size} full_scan={} full_lock={full_time:?} indexed_scan={selected} indexed_lock={indexed_time:?}",
                500 * size
            );
        }
    }

    /// 同じ ID の記録が複数のページにあっても、勧告は記録ごとに残す (後の記録の別名や重大度を
    /// 落とさない)。`check` が返す ID の一覧には 1 回だけ出す。
    #[tokio::test]
    async fn a_record_repeated_across_pages_keeps_its_aliases_and_is_listed_once() {
        let (url, _) = serve_osv(|_, body| {
            let text = match body["page_token"].as_str() {
                None => r#"{"vulns":[{"id":"TEST-1"}],"next_page_token":"page-2"}"#,
                Some(_) => r#"{"vulns":[{"id":"TEST-1","aliases":["MAL-2026-1"]}]}"#,
            };
            ("200 OK", text.into())
        });
        let checker = OsvChecker::with_api(&url, MAX_CONCURRENT_REQUESTS);
        let advisories = checker
            .advisories("crates.io", "library", "1.0.0")
            .await
            .unwrap();
        assert_eq!(advisories.len(), 2);
        assert!(advisories.iter().any(Advisory::malicious));
        assert_eq!(
            checker.check("crates.io", "library", "1.0.0").await,
            Ok(OsvCheck::Vulnerable(vec!["TEST-1".to_string()]))
        );
    }
}
