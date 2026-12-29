//! 実行全体で共有するバージョン取得、キャッシュ、並行数制御。

use super::RegistryAdapter;
use crate::domain::{Dependency, Language};
use crate::error::RegistryError;
use crate::update::VersionInfo;
use chrono::{DateTime, Utc};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, Semaphore};

/// バージョン情報のキャッシュ (言語, パッケージ名) をキーとする。
pub type VersionCache = Arc<Mutex<HashMap<(Language, String), Vec<VersionInfo>>>>;
/// 版一覧は宣言間で共有する。公開型 VersionCache は従来の値型を保つ。
pub(crate) type SharedVersions = Arc<Vec<VersionInfo>>;

#[derive(Default)]
pub(crate) struct VersionLists(HashMap<(Language, String), SharedVersions>);

impl VersionLists {
    pub(crate) fn insert(
        &mut self,
        key: (Language, String),
        versions: Vec<VersionInfo>,
    ) -> SharedVersions {
        let shared = Arc::new(versions);
        self.0.insert(key, Arc::clone(&shared));
        shared
    }

    pub(crate) fn insert_if_absent(&mut self, key: (Language, String), versions: Vec<VersionInfo>) {
        self.0.entry(key).or_insert_with(|| Arc::new(versions));
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, key: &(Language, String)) -> bool {
        self.0.contains_key(key)
    }
}

type SourceAdapters =
    std::sync::Mutex<HashMap<(Language, String), Arc<dyn RegistryAdapter + Send + Sync>>>;
type VersionFetchLocks = Arc<Mutex<HashMap<(Language, String), Arc<Mutex<Option<RegistryError>>>>>>;
/// (言語, パッケージのキャッシュキー, 版) → 公開日 (公開日が無いと分かった版は `None`)
type ReleaseDates = Mutex<HashMap<(Language, String, String), Option<DateTime<Utc>>>>;
/// crate 名 (小文字) → sparse index に載った各版の依存。取得できなかったときは理由
pub(crate) type PublishedReleases =
    Arc<Mutex<HashMap<String, Arc<Result<Vec<super::PublishedRelease>, String>>>>>;

/// 通常チェック・同期・lock 監査で同じ取得状態を共有する。
pub(crate) struct VersionFetcher {
    pub(crate) cache: Mutex<VersionLists>,
    fetch_locks: VersionFetchLocks,
    /// 版一覧と同じ実行・取得元の範囲で、版ごとのリポジトリやタグの原綴りも共有する。
    source_adapters: SourceAdapters,
    /// 解決した公開日。レジストリが公開日を持たないと答えた版 (`None`) も覚え、問い合わせ直さない
    release_dates: ReleaseDates,
    /// crates.io の各版が宣言する依存 (#236)。完全一致の宣言では候補取得時に読めた分を共有し、
    /// それ以外は要求をそろえる段で必要になったときだけ取得する。取得の失敗も覚える
    pub(crate) published: PublishedReleases,
    general_semaphore: Semaphore,
    crates_io_semaphore: Semaphore,
    /// 公開日の取得の同時実行数。依存の確認の前半 (候補の公開日) と後半 (OSV で候補を
    /// 退けた後の再解決) の両方から呼ばれるので、依存の並列度とは別に抑える
    release_date_semaphore: Semaphore,
}

/// 公開日の取得の同時実行数の上限 (依存の確認の並列度の上限と同じ)
const RELEASE_DATE_CONCURRENCY: usize = 16;

impl VersionFetcher {
    fn cache_key(
        adapter: &(dyn RegistryAdapter + Send + Sync),
        package: &str,
    ) -> (Language, String) {
        // 取得時には原綴りを渡し、キーだけを NuGet の登録 URL と PyPI の事前取得に合わせる。
        let language = adapter.language();
        let package: Cow<'_, str> = match language {
            Language::NuGet => package.to_ascii_lowercase().into(),
            Language::Python if super::is_valid_pypi_package_name(package) => {
                crate::manifest::normalize_python_package_name(package).into()
            }
            _ => package.into(),
        };
        let scope = adapter.cache_scope();
        if scope.is_empty() {
            (language, package.into_owned())
        } else {
            (language, format!("{scope}\0{package}"))
        }
    }

    pub(crate) fn new(general_concurrency: usize, crates_io_concurrency: usize) -> Self {
        Self {
            cache: Mutex::default(),
            fetch_locks: Arc::new(Mutex::new(HashMap::new())),
            source_adapters: SourceAdapters::default(),
            release_dates: Mutex::new(HashMap::new()),
            published: Arc::default(),
            general_semaphore: Semaphore::new(general_concurrency),
            crates_io_semaphore: Semaphore::new(crates_io_concurrency),
            release_date_semaphore: Semaphore::new(RELEASE_DATE_CONCURRENCY),
        }
    }

    /// Maven と Swift は版一覧を取得したアダプタに公開日の照会先を保持する。
    /// Maven の scope はライブラリ用・プラグイン用それぞれのリポジトリの順序を含む。
    pub(crate) fn source_adapter(
        &self,
        adapter: impl RegistryAdapter + 'static,
    ) -> Arc<dyn RegistryAdapter + Send + Sync> {
        let key = (adapter.language(), adapter.cache_scope());
        self.source_adapters
            .lock()
            .unwrap()
            .entry(key)
            .or_insert_with(|| Arc::new(adapter))
            .clone()
    }

    /// Go の +incompatible を使っている宣言だけ、通常は外す旧形式のタグも候補にする。
    pub(crate) async fn fetch_for_dependency(
        &self,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        dep: &Dependency,
    ) -> Result<SharedVersions, RegistryError> {
        if dep.language == Language::Go
            && super::go_proxy::is_incompatible_version(&dep.version_spec.raw)
        {
            self.fetch_scoped(
                adapter,
                &dep.name,
                std::slice::from_ref(&dep.version_spec.raw),
            )
            .await
        } else {
            self.fetch(adapter, &dep.name).await
        }
    }

    /// 同時実行制御とキャッシュ付きでレジストリからバージョンを取得する
    pub(crate) async fn fetch(
        &self,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        package: &str,
    ) -> Result<SharedVersions, RegistryError> {
        self.fetch_scoped(adapter, package, &[]).await
    }

    async fn fetch_scoped(
        &self,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        package: &str,
        incompatible: &[String],
    ) -> Result<SharedVersions, RegistryError> {
        // mise は現在ディレクトリと native age により一覧自体が変わる。
        // その一覧を別の age スコープへ再利用しない (mise 自身のリモートキャッシュは使える)。
        if adapter.language() == Language::Mise {
            let _permit = self.general_semaphore.acquire().await.unwrap();
            return adapter.fetch_versions(package).await.map(Arc::new);
        }
        let mut cache_key = Self::cache_key(adapter, package);
        if !incompatible.is_empty() {
            // 版一覧とその取得失敗を通常版の宣言に流用しない。公開日は同じタグで共通。
            cache_key.1.push_str("\0+incompatible");
        }

        // まずキャッシュを確認
        {
            let cache = self.cache.lock().await;
            if let Some(cached) = cache.0.get(&cache_key) {
                return Ok(cached.clone());
            }
        }

        // 同一キーの取得だけを直列化する。異なるパッケージの並列性は維持する。
        let fetch_lock = {
            let mut locks = self.fetch_locks.lock().await;
            Arc::clone(locks.entry(cache_key.clone()).or_default())
        };
        let mut failure = fetch_lock.lock().await;

        // キー単位ロックの待機中に先行取得が完了している場合はキャッシュを返す。
        {
            let cache = self.cache.lock().await;
            if let Some(cached) = cache.0.get(&cache_key) {
                return Ok(cached.clone());
            }
        }

        // 再試行を使い切った結果もこの実行の同一スコープだけで共有する。
        if let Some(error) = failure.as_ref() {
            return Err(error.clone());
        }
        // レジストリに応じて適切なセマフォを使用
        let semaphore = if adapter.language() == Language::Rust {
            &self.crates_io_semaphore
        } else {
            &self.general_semaphore
        };

        let _permit = semaphore.acquire().await.unwrap();

        let result = if incompatible.is_empty() {
            adapter.fetch_versions(package).await
        } else {
            adapter
                .fetch_versions_including(package, incompatible)
                .await
        }
        .inspect_err(|error| {
            *failure = Some(error.clone());
        })?;

        Ok(self.cache.lock().await.insert(cache_key, result))
    }

    /// この実行で既に解決した公開日。まだ問い合わせていなければ `None`、
    /// 公開日が無いと分かっていれば `Some(None)`。
    pub(crate) async fn cached_release_date(
        &self,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        package: &str,
        version: &str,
    ) -> Option<Option<DateTime<Utc>>> {
        let package_key = Self::cache_key(adapter, package);
        let key = (package_key.0, package_key.1, version.to_string());
        self.release_dates.lock().await.get(&key).copied()
    }

    /// 同じ実行内のマニフェスト間で、解決済みの公開日を共有する。
    pub(crate) async fn release_date(
        &self,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        package: &str,
        version: &str,
    ) -> Result<Option<DateTime<Utc>>, String> {
        let package_key = Self::cache_key(adapter, package);
        let key = (package_key.0, package_key.1.clone(), version.to_string());
        if let Some(date) = self.release_dates.lock().await.get(&key) {
            return Ok(*date);
        }
        let fetch_lock = {
            let mut locks = self.fetch_locks.lock().await;
            Arc::clone(locks.entry(package_key).or_default())
        };
        let _guard = fetch_lock.lock().await;
        if let Some(date) = self.release_dates.lock().await.get(&key) {
            return Ok(*date);
        }
        let _permit = self.release_date_semaphore.acquire().await.unwrap();
        let date = adapter
            .fetch_release_date(package, version)
            .await
            .map_err(|error| error.to_string())?;
        self.release_dates.lock().await.insert(key, date);
        Ok(date)
    }

    /// install がキャッシュにない版 (`required`) を選んだ場合に、一覧を取り直して
    /// キャッシュを更新する。`required` の版が速い取得元にまだ無ければ、アダプタは
    /// 別の取得元を使う (crates.io は sparse index の代わりに API)。
    pub(crate) async fn refresh(
        &self,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        package: &str,
        required: &[String],
    ) -> Result<SharedVersions, String> {
        let _permit = self
            .crates_io_semaphore
            .acquire()
            .await
            .map_err(|error| error.to_string())?;
        let versions = adapter
            .fetch_versions_including(package, required)
            .await
            .map_err(|error| error.to_string())?;
        Ok(self
            .cache
            .lock()
            .await
            .insert(Self::cache_key(adapter, package), versions))
    }

    /// crates.io の sparse index から、公開済みの各版が宣言する依存を取る (#236)。
    /// 同じ crate の取得は実行全体で 1 回にまとめ、失敗も結果として共有する。
    pub(crate) async fn published_releases(
        &self,
        adapter: &super::CratesIoAdapter,
        package: &str,
    ) -> Arc<Result<Vec<super::PublishedRelease>, String>> {
        let key = package.to_ascii_lowercase();
        if let Some(cached) = self.published.lock().await.get(&key) {
            return Arc::clone(cached);
        }
        let fetch_lock = {
            let mut locks = self.fetch_locks.lock().await;
            Arc::clone(
                locks
                    .entry((Language::Rust, format!("\0index\0{key}")))
                    .or_default(),
            )
        };
        let _guard = fetch_lock.lock().await;
        if let Some(cached) = self.published.lock().await.get(&key) {
            return Arc::clone(cached);
        }
        let result = {
            let _permit = self.crates_io_semaphore.acquire().await.unwrap();
            adapter
                .fetch_published_releases(package)
                .await
                .map_err(|error| error.to_string())
        };
        let result = Arc::new(result);
        self.published.lock().await.insert(key, Arc::clone(&result));
        result
    }

    /// 監査中に取得済みの版一覧 (レジストリへは問い合わせない)
    pub(crate) async fn cached(
        &self,
        adapter: &(dyn RegistryAdapter + Send + Sync),
        package: &str,
    ) -> Option<SharedVersions> {
        let cache = self.cache.lock().await;
        cache.0.get(&Self::cache_key(adapter, package)).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CountingAdapter {
        language: Language,
        scope: &'static str,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl CountingAdapter {
        fn new(language: Language) -> Self {
            Self {
                language,
                scope: "",
                calls: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl RegistryAdapter for CountingAdapter {
        fn language(&self) -> Language {
            self.language
        }

        fn registry_name(&self) -> &'static str {
            "counting"
        }

        fn cache_scope(&self) -> String {
            self.scope.to_owned()
        }

        async fn fetch_versions(&self, package: &str) -> Result<Vec<VersionInfo>, RegistryError> {
            self.calls.lock().unwrap().push(package.to_owned());
            tokio::task::yield_now().await;
            Ok(vec![VersionInfo::undated("1.0.0")])
        }
    }

    #[tokio::test]
    async fn concurrent_aliases_share_one_fetch_per_language_and_scope() {
        let fetcher = VersionFetcher::new(2, 1);
        for (language, alias, distinct) in [
            (Language::NuGet, "Foo-Bar", "foo_bar"),
            (Language::Python, "Foo._-Bar", "foobar"),
        ] {
            let mut adapter = CountingAdapter::new(language);
            adapter.scope = "Feed";
            let (first, second) = tokio::join!(
                biased;
                fetcher.fetch(&adapter, alias),
                fetcher.fetch(&adapter, "foo-bar"),
            );
            let versions = first.unwrap();
            assert!(Arc::ptr_eq(&versions, &second.unwrap()));
            let cached = fetcher.cached(&adapter, "FOO-BAR").await.unwrap();
            assert!(Arc::ptr_eq(&versions, &cached));
            assert_eq!(adapter.calls.lock().unwrap().as_slice(), [alias]);
            assert!(fetcher.cached(&adapter, distinct).await.is_none());
            adapter.scope = "feed";
            assert!(fetcher.cached(&adapter, alias).await.is_none());
        }
    }

    #[tokio::test]
    async fn pypi_alias_reuses_prefetched_versions() {
        let fetcher = VersionFetcher::new(2, 1);
        let adapter = CountingAdapter::new(Language::Python);
        fetcher.cache.lock().await.insert_if_absent(
            (Language::Python, "foo-bar".into()),
            vec![VersionInfo::undated("2.0.0")],
        );
        let versions = fetcher.fetch(&adapter, "Foo_Bar").await.unwrap();
        assert_eq!(versions[0].version, "2.0.0");
        assert!(adapter.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn invalid_names_and_case_sensitive_packages_keep_distinct_keys() {
        for (language, package) in [
            (Language::Python, "_Foo.Bar"),
            // Kelvin 記号を Unicode の小文字化で ASCII の k に変えると、package と混ざる。
            (Language::NuGet, "pac\u{212A}age"),
            (Language::Go, "example.org/Foo"),
        ] {
            let adapter = CountingAdapter::new(language);
            assert_eq!(VersionFetcher::cache_key(&adapter, package).1, package);
        }
    }
}
