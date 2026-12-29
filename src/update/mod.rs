//! 依存関係の更新判定ロジック。
//!
//! 提供内容:
//! - CLI 引数から組み立てる更新フィルタ
//! - レジストリから取得したリリース日時付きバージョン情報
//! - 更新するかスキップするかを決める判定エンジン

pub(crate) mod age_policy;
mod filter;
mod implicit_upper;
pub(crate) mod owners;
pub(crate) mod trusted;
mod version_info;
pub use trusted::{Source, TrustedPackage};

pub use age_policy::{AgeExemption, AgeExemptions, AgePolicy, PublisherEvidence};
pub use filter::UpdateFilter;
pub(crate) use version_info::{NumericIdentifier, numeric_core};
pub use version_info::{
    VersionInfo, compare_semver_versions, compare_versions, is_prerelease_version,
};
// Python の PEP 440 (local version / epoch 等) を含む言語別比較を OSV フォールバック等から
// 直接呼び出せるように公開する。
pub use version_info::compare_python_versions;

use crate::domain::{ChangeLevel, Dependency, Language, SkipReason, UpdateResult, VersionSpecKind};
use chrono::{DateTime, Utc};
use regex::Regex;
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// レンジの上限制約抽出で共通利用するバージョントークン。
/// PEP 440 の epoch (`1!2.0`) も 1 トークンとして扱う。これがないと
/// `<1!2.0` の上限が `1` に丸まり、epoch 付きの候補が全滅する。
const VERSION_TOKEN: &str = r"[vV]?(?:\d+!)?\d+(?:\.\d+)*(?:[A-Za-z._+-][0-9A-Za-z._+-]*)?";
/// Maven レンジ専用のバージョントークン。
/// Gradle の順序付け規則に合わせ、`.`, `-`, `_`, `+` 区切りと英数字混在パートを許容する。
const MAVEN_VERSION_TOKEN: &str = r"[vV]?\d[0-9A-Za-z]*(?:[.\-_+][0-9A-Za-z]+)*";
/// ワイルドカードセグメントを含みうる端点用トークン (node-semver の XRANGEPLAIN 相当)。
///
/// `VERSION_TOKEN` は数値セグメントしか受理しないため、`1.2.x - 2.3.x` のような
/// x-range 端点を持つハイフンレンジや `<=2.x` の上限を 1 つも拾えない。パーサ側は
/// これらを Range として受理するので、上限抽出が追随しないと上限フィルタが丸ごと
/// 効かなくなり、下限が上限を追い越した空レンジ (`4.17.x - 2.3.x`) を書き戻して
/// `npm install` を壊していた。
///
/// `VERSION_TOKEN` と同じく PEP 440 の epoch (`1!2.0`) も 1 トークンとして扱う。
/// これを落とすと `<=1!2.0` の上限が `1` に丸まり、epoch 付きの候補が全滅する。
const WILDCARD_BOUND_TOKEN: &str =
    r"[vV]?(?:\d+!)?(?:\d+|[xX*])(?:\.(?:\d+|[xX*]))*(?:[A-Za-z._+-][0-9A-Za-z._+-]*)?";

/// Range 制約から包含上限 (`<=X`) を抽出する正規表現。
/// ワイルドカードを含む上限 (`<=2.x`) も拾い、`strip_wildcard_tail` で
/// node-semver と同じ排他的上限 (`<3.0.0`) へ変換する。
static UPPER_BOUND_LTE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"<=\s*({WILDCARD_BOUND_TOKEN})")).unwrap());
/// Range 制約から排他的上限 (`<X`) を抽出する正規表現。
static UPPER_BOUND_LT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"<\s*({WILDCARD_BOUND_TOKEN})")).unwrap());
/// Swift の閉区間 (`A...B`) から上限を抽出する正規表現。
static UPPER_BOUND_SWIFT_CLOSED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\.\.\.\s*({VERSION_TOKEN})")).unwrap());
/// Swift の半開区間 (`A..<B`) から上限を抽出する正規表現。
static UPPER_BOUND_SWIFT_HALF_OPEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\.\.<\s*({VERSION_TOKEN})")).unwrap());
/// ハイフンレンジ (`A - B`) から上限を抽出する正規表現。
/// npm / Composer の仕様どおりハイフンの前後にスペースを必須とし、
/// Maven の qualifier 付き下限 (`[1.0-2,2.0)` の `1.0-2`) への誤マッチを防ぐ。
static UPPER_BOUND_HYPHEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"{WILDCARD_BOUND_TOKEN}\s+-\s+({WILDCARD_BOUND_TOKEN})"
    ))
    .unwrap()
});
/// Maven 形式レンジ (`[1.0,2.0)`, `(,2.0]`) を解釈する正規表現。
static MAVEN_RANGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^([\[\(\]])\s*({MAVEN_VERSION_TOKEN})?\s*,\s*({MAVEN_VERSION_TOKEN})?\s*([\]\)\[])$"
    ))
    .unwrap()
});
/// PEP 440 の prefix-match wildcard (`==1.2.*`) を上限制約として解釈する正規表現。
/// `==1.2.*` は `>=1.2.0, <1.3.0` 相当なので、`.*` 直前のリリースセグメントを +1 した
/// 排他的上限を導出する。epoch (`1!2.0.*`) と `v` 接頭辞も許容する。
/// `!=1.2.*` は除外制約であり上限ではないため、ここでは `==` のみを対象にする。
static PEP440_PREFIX_MATCH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^==\s*[vV]?((?:\d+!)?\d+(?:\.\d+)*)\.\*$").unwrap());
/// PEP 440 の compatible release (`~=1.2.3`) を上限制約として解釈する正規表現。
/// `~=1.2.3` は `>=1.2.3, <1.3.0`、`~=1.2` は `>=1.2, <2.0` 相当。最後のリリースセグメントを
/// 落とした prefix を +1 した排他的上限を導出する。epoch (`1!2.3`) と `v` 接頭辞も許容する。
/// 2 セグメント未満 (`~=1`) は PEP 440 上無効なので parser がスキップ済み。
static PEP440_COMPATIBLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^~=\s*[vV]?((?:\d+!)?\d+(?:\.\d+)+)$").unwrap());
/// 複合制約 (`~=1.2, <5.0`) の中に現れる compatible release / prefix-match を拾う
/// アンカーなし版。完全アンカー版だけだと `~=1.2` が持つ暗黙上限 `<2.0` が落ち、
/// `<5.0` だけが上限になって元の制約が一度も許可していない版へ更新してしまう。
/// `~=` は npm / Cargo / Composer / Maven / Swift のいずれの構文にも現れないため
/// 他エコシステムの Range 文字列へは誤マッチしない。
static PEP440_COMPATIBLE_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"~=\s*[vV]?((?:\d+!)?\d+(?:\.\d+)+)").unwrap());
static PEP440_PREFIX_MATCH_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"==\s*[vV]?((?:\d+!)?\d+(?:\.\d+)*)\.\*").unwrap());

fn normalize_bound_version(version: &str) -> String {
    version_info::strip_ascii_v_prefix(version).to_string()
}

/// 端点のワイルドカードセグメント以降を切り落とし、残った部分指定を返す。
///
/// node-semver はワイルドカードを含む端点を「そのセグメント以降は任意」と読むため、
/// `2.3.x` は `<2.4.0`、`2.x` は `<3.0.0` と等価になる。切り落とした結果は部分指定
/// (`2.3` / `2`) なので、既存の「最終セグメント +1 の排他的上限」ロジックへそのまま
/// 渡せば同じ上限が得られる。
///
/// 先頭セグメントがワイルドカード (`* - 2.0.0` / `<=x`) の場合は上限を決められない
/// ため `None` を返し、呼び出し側で上限なしとして扱う。
fn strip_wildcard_tail(version: &str) -> Option<String> {
    match crate::domain::wildcard_prefix(version) {
        Some("") => None,
        Some(prefix) => Some(prefix.to_string()),
        None => Some(version.to_string()),
    }
}

/// `<=` に部分バージョン (`<=0.61` / `<=2.0`) を書いたとき、その系列全体
/// (`0.61.*` / `2.0.*`) を含むエコシステムかを返す。
///
/// - Rust (semver crate): `matches_impl` の `Op::LessEq` は `matches_exact || matches_less` で、
///   `matches_exact` は comparator に patch が無ければ patch を比較しない。
///   よって `<=0.61` は `0.61.2` にマッチする
/// - Node (node-semver): `replaceXRange` が `<=2.0` を `<2.1.0` へ書き換える
/// - PEP 440 / RubyGems / Composer: `<=1.2` は単純比較なので `1.2.1` を含まない
/// - Java (Maven レンジ) は `MAVEN_RANGE_RE` の経路で処理されるためここには来ない
///
/// 実在例: `terminal_size` / `winreg` / `colored` / `tray-icon` などが
/// `windows-sys = ">=0.59, <=0.61"` と書いている。包含上限のまま読むと `0.61.1` 以降が
/// 候補から落ち、`0.61.0` を書き戻した後は毎回 AlreadyLatest になって
/// `0.61.2` へ永久に到達できなかった。
fn partial_upper_bound_covers_series(language: Language) -> bool {
    matches!(language, Language::Rust | Language::Node)
}

/// npm / Composer のハイフンレンジ右辺を上限制約へ正規化する。
///
/// 右辺が部分指定 (`2`, `2.3`) の場合はワイルドカード展開後の排他的上限へ進める。
/// 例:
/// - `1 - 2` -> `<3`
/// - `1.2 - 2.3` -> `<2.4`
/// - `1.2.3 - 2.3.4` -> `<=2.3.4`
fn normalize_hyphen_upper_bound(version: &str) -> (String, bool) {
    let normalized = normalize_bound_version(version);

    // 修飾子付きや 3 セグメント以上の指定はその値自体を包含上限として扱う。
    if normalized.contains(['-', '+']) {
        return (normalized, true);
    }

    // `2.3.x` / `2.x` はワイルドカード以降を落とし、残った部分指定を排他的上限へ
    // 展開する (node-semver: `2.3.x` -> `<2.4.0`、`2.x` -> `<3.0.0`)。
    // 先頭がワイルドカードなら上限を決められないので、値そのものを包含上限として
    // 返す (後段の比較で候補が不当に絞られないよう、この形は parser 側が弾く)。
    let Some(normalized) = strip_wildcard_tail(&normalized) else {
        return (normalized, true);
    };

    if !(1..=2).contains(&normalized.split('.').count()) {
        return (normalized, true);
    }

    match increment_release_prefix(&normalized) {
        Some(upper) => (upper, false),
        None => (normalized, true),
    }
}

/// 機械整数へ変換せず、検証済みの10進数を桁上がりさせる。
fn increment_decimal(value: &str) -> Option<String> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut digits = value.as_bytes().to_vec();
    for digit in digits.iter_mut().rev() {
        if *digit < b'9' {
            *digit += 1;
            return String::from_utf8(digits).ok();
        }
        *digit = b'0';
    }
    Some(format!("1{}", "0".repeat(digits.len())))
}

/// PEP 440 prefix-match wildcard (`==1.2.*`) のリリース部を +1 して排他的上限を作る。
///
/// 例:
/// - `1.2` -> `1.3`
/// - `1` -> `2`
/// - epoch 付き `1!2.3` -> `1!2.4`
fn increment_release_prefix(prefix: &str) -> Option<String> {
    let (epoch, release) = prefix
        .split_once('!')
        .map_or((None, prefix), |(e, r)| (Some(e), r));
    let mut parts = Vec::new();
    for part in release.split('.') {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let normalized = part.trim_start_matches('0');
        parts.push(
            if normalized.is_empty() {
                "0"
            } else {
                normalized
            }
            .to_string(),
        );
    }
    let last = parts.last_mut()?;
    *last = increment_decimal(last)?;
    let upper = parts.join(".");
    Some(epoch.map_or_else(|| upper.clone(), |e| format!("{e}!{upper}")))
}

/// PEP 440 compatible release (`~=A.B.C`) の排他的上限を導出する。
/// 最後のリリースセグメントを落とした prefix に `increment_release_prefix` を適用する。
/// `~=1.2.3` -> `1.3`、`~=1.2` -> `2`、epoch 付き `~=1!2.3.4` -> `1!2.4`。
fn compatible_release_upper_bound(release: &str) -> Option<String> {
    let (epoch, core) = release
        .split_once('!')
        .map_or((None, release), |(e, r)| (Some(e), r));
    let segments: Vec<&str> = core.split('.').collect();
    if segments.len() < 2 {
        return None;
    }
    let prefix_core = segments[..segments.len() - 1].join(".");
    let prefix = epoch.map_or_else(|| prefix_core.clone(), |e| format!("{e}!{prefix_core}"));
    increment_release_prefix(&prefix)
}

/// 2 つの上限制約候補からより厳しい方を選ぶ。
/// バージョンが小さい方が厳しい。同値なら排他的 (`<`) を包含 (`<=`) より優先する。
fn stricter_upper_bound(
    best: Option<(String, bool)>,
    candidate: (String, bool),
    language: Language,
) -> Option<(String, bool)> {
    match best {
        None => Some(candidate),
        Some(current) => match compare_language_versions(language, &candidate.0, &current.0) {
            std::cmp::Ordering::Less => Some(candidate),
            std::cmp::Ordering::Equal if current.1 && !candidate.1 => Some(candidate),
            _ => Some(current),
        },
    }
}

/// Range 制約文字列から上限バージョンと包含可否を取り出す。
///
/// 戻り値は `(upper_bound, inclusive)`:
/// - `<X` と `A..<B` は `(X, false)`
/// - `<=X` と `A...B` は `(X, true)`
///
/// `<` / `<=` が複数並ぶ場合 (例: `>=1,<2,<=3`) は最も厳しい上限を採用する。
///
/// `<=` に部分バージョン (`<=0.61` / `<=2.0`) が来たときの意味はエコシステムで割れる
/// ため `language` を取る (`partial_upper_bound_covers_series` を参照)。
fn extract_upper_bound(raw: &str, language: Language) -> Option<(String, bool)> {
    let trimmed = raw.trim();
    let trimmed = trimmed
        .split_once("!!")
        .map(|(range, _)| range.trim())
        .unwrap_or(trimmed);

    // Maven 形式レンジは完全アンカー付きなので最初に評価する。
    // `[1.0-2,2.0)` のような qualifier 付き下限がハイフンレンジ等へ誤マッチして
    // 誤った上限 (充足不能レンジ) を返すのを防ぐ。
    if let Some(caps) = MAVEN_RANGE_RE.captures(trimmed) {
        let upper = caps.get(3).map(|m| m.as_str()).unwrap_or("").trim();
        if !upper.is_empty() {
            let inclusive = caps.get(4).map(|m| m.as_str()) == Some("]");
            return Some((normalize_bound_version(upper), inclusive));
        }
        // 上限なしの Maven レンジ (`[1.0,)`) を他形式として再解釈しない
        return None;
    }

    // PEP 440 の prefix-match wildcard (`==1.2.*`) は `<次セグメント` 相当の排他的上限を持つ。
    // 完全アンカー (`^==...\.\*$`) なので他言語の Range 文字列には誤マッチしない。
    if let Some(caps) = PEP440_PREFIX_MATCH_RE.captures(trimmed)
        && let Some(prefix) = caps.get(1)
        && let Some(upper) = increment_release_prefix(prefix.as_str())
    {
        return Some((upper, false));
    }

    // PEP 440 の compatible release (`~=1.2.3`) は `<次セグメント` 相当の排他的上限を持つ。
    // 完全アンカー (`^~=...$`) なので他言語の Range 文字列には誤マッチしない。
    if let Some(caps) = PEP440_COMPATIBLE_RE.captures(trimmed)
        && let Some(release) = caps.get(1)
        && let Some(upper) = compatible_release_upper_bound(release.as_str())
    {
        return Some((upper, false));
    }

    if let Some(caps) = UPPER_BOUND_SWIFT_HALF_OPEN_RE.captures(trimmed)
        && let Some(m) = caps.get(1)
    {
        return Some((normalize_bound_version(m.as_str()), false));
    }

    // `<` / `<=` は複数並びうる (例: `>=1,<2,<=3`)。全マッチを収集し、
    // 最も厳しい上限 (最小バージョン、同値なら排他的) を採用する。
    let mut best: Option<(String, bool)> = None;
    for caps in UPPER_BOUND_LTE_RE.captures_iter(trimmed) {
        if let Some(m) = caps.get(1) {
            // `<=2.x` は node-semver では `<3.0.0` (replaceXRange がリリースを +1 して
            // 排他的上限へ変換する)。包含上限のまま `<=2` と読むと 2.0.1 以降の候補を
            // すべて落とし、有効な更新を無言で取りこぼす。
            //
            // ワイルドカードを書かない部分バージョン (`<=0.61` / `<=2.0`) も Cargo と npm
            // では同じ意味になるため、同じ経路で排他的上限へ展開する
            // (`partial_upper_bound_covers_series` を参照)。
            let bound = if (language != Language::Ruby && m.as_str().contains(['x', 'X', '*']))
                || partial_upper_bound_covers_series(language)
            {
                normalize_hyphen_upper_bound(m.as_str())
            } else {
                (normalize_bound_version(m.as_str()), true)
            };
            best = stricter_upper_bound(best, bound, language);
        }
    }
    for caps in UPPER_BOUND_LT_RE.captures_iter(trimmed) {
        if let Some(m) = caps.get(1) {
            let upper = normalize_bound_version(m.as_str());
            // npm の `<2.x` は `<2.0.0`。Ruby の `.x` は通常の版識別子なので保持する。
            let upper = if language == Language::Ruby {
                upper
            } else {
                strip_wildcard_tail(&upper).unwrap_or(upper)
            };
            best = stricter_upper_bound(best, (upper, false), language);
        }
    }
    // 複合制約に混ざった PEP 440 の暗黙上限 (`~=1.2` の `<2.0`、`==1.2.*` の `<1.3`) も
    // 明示的な `<` / `<=` と同じ土俵で比較し、最も厳しいものを採用する。
    for caps in PEP440_COMPATIBLE_TOKEN_RE.captures_iter(trimmed) {
        if let Some(upper) = caps
            .get(1)
            .and_then(|m| compatible_release_upper_bound(m.as_str()))
        {
            best = stricter_upper_bound(best, (upper, false), language);
        }
    }
    for caps in PEP440_PREFIX_MATCH_TOKEN_RE.captures_iter(trimmed) {
        if let Some(upper) = caps
            .get(1)
            .and_then(|m| increment_release_prefix(m.as_str()))
        {
            best = stricter_upper_bound(best, (upper, false), language);
        }
    }
    // 比較子の組の中の `^` / `~` / `~>` / x-range / 裸の版の暗黙の上限 (`>=1.2.5 ^1.2.0` の
    // `<2.0.0`) も同じ土俵で比較する。読まないと下限だけを進めて、充足できない範囲
    // (`>=2.0.0 ^1.2.0`) を書き込む (#99)
    for bound in implicit_upper::implicit_upper_bounds(trimmed, language) {
        best = stricter_upper_bound(best, bound, language);
    }
    if best.is_some() {
        return best;
    }

    if let Some(caps) = UPPER_BOUND_SWIFT_CLOSED_RE.captures(trimmed)
        && let Some(m) = caps.get(1)
    {
        return Some((normalize_bound_version(m.as_str()), true));
    }

    if let Some(caps) = UPPER_BOUND_HYPHEN_RE.captures(trimmed)
        && let Some(m) = caps.get(1)
    {
        return Some(normalize_hyphen_upper_bound(m.as_str()));
    }

    None
}

/// 依存関係を更新するかどうかを判断するエンジン
pub struct UpdateJudge {
    /// フィルタ設定
    filter: UpdateFilter,
    mise_change_limits: BTreeMap<String, ChangeLevel>,
    /// age 計算に使う現在時刻
    now: DateTime<Utc>,
}

/// [`UpdateJudge::release_date_candidates`] の結果。どちらも age の前の絞り込み
/// (安定版・範囲の上限・reject) を通った、現在版より新しい版の添字。
/// 同じ表記の版が複数あっても、公開日を元の要素に書き戻す。
pub(crate) struct ReleaseDateCandidates {
    /// `--max-change` を超えない版。judge が選ぶ順 (新しい順)
    pub(crate) within: Vec<usize>,
    /// `--max-change` を超える版。現在版に近い順。この中に期間を満たす版があると、
    /// judge は `--max-change` で止まったと報告する
    pub(crate) beyond: Vec<usize>,
}

impl UpdateJudge {
    /// 指定されたフィルタで `UpdateJudge` を作る
    pub fn new(filter: UpdateFilter) -> Self {
        Self::with_time(filter, Utc::now())
    }

    /// テスト用に現在時刻を差し替えて `UpdateJudge` を作る
    pub fn with_time(filter: UpdateFilter, now: DateTime<Utc>) -> Self {
        Self {
            filter,
            now,
            mise_change_limits: BTreeMap::new(),
        }
    }

    pub(crate) fn with_mise_change_limits(mut self, limits: BTreeMap<String, ChangeLevel>) -> Self {
        self.mise_change_limits = limits;
        self
    }

    fn max_change_for(&self, dependency: &Dependency) -> Option<ChangeLimit> {
        let limit = match dependency.language {
            Language::Mise => self
                .mise_change_limits
                .get(&dependency.name)
                .copied()
                .or(self.filter.max_change),
            _ => self.filter.max_change,
        };
        // major ならどの更新幅も通る。mise のツール別設定を優先した後で判定する。
        Some(ChangeLimit {
            max: limit.filter(|&max| max != ChangeLevel::Major)?,
            current: ChangeLevel::core(dependency.version())?,
        })
    }

    /// 依存関係を処理対象にすべきか確認する
    /// スキップする場合は `Some(SkipReason)`、処理する場合は `None` を返す
    pub fn should_skip(&self, dependency: &Dependency) -> Option<SkipReason> {
        // 言語フィルタを確認する
        if !self.filter.should_process_language(dependency.language) {
            return Some(SkipReason::LanguageFiltered);
        }

        // パッケージフィルタ（exclude/only）を確認する。
        // Cargo のリネーム依存 (manifest_name) を考慮する判定は UpdateFilter 側へ集約している。
        if let Some(reason) = self.filter.package_filter_skip_reason(dependency) {
            return Some(reason);
        }

        // GoPinned (// pinned コメント付き) は always_pinned に関係なくスキップ
        if dependency.version_spec.kind == VersionSpecKind::GoPinned && !self.filter.include_pinned
        {
            return Some(SkipReason::Pinned);
        }

        // pinned 扱いのバージョンを確認する
        // Go や Java のように常に固定指定として扱う言語は `--include-pinned` なしでも処理する
        if dependency.is_pinned()
            && !self.filter.include_pinned
            && !dependency.language.always_pinned()
        {
            return Some(SkipReason::Pinned);
        }

        None
    }

    /// 利用可能バージョンをもとに更新要否を判定する。
    ///
    /// 内部では候補を段階的に絞り込む:
    ///   1. `should_skip` (前段の言語/パッケージ/pinned フィルタ)
    ///   2. プレリリース除外 (`stable_candidates`)
    ///   3. Range 上限・除外指定など (`candidates_before_age`)
    ///   4. age 制約 (`apply_age_filter`)
    ///   5. `--max-change` 上限 (`apply_max_change_filter`)
    ///   6. ダウングレード防止と更新可否確定 (`select_latest_candidate`)
    pub fn judge(
        &self,
        dependency: &Dependency,
        available_versions: &[VersionInfo],
    ) -> UpdateResult {
        self.judge_with_requires_python(dependency, available_versions, None)
    }

    pub(crate) fn judge_with_requires_python(
        &self,
        dependency: &Dependency,
        available_versions: &[VersionInfo],
        requires_python: Option<&pep440_rs::VersionSpecifiers>,
    ) -> UpdateResult {
        if let Some(reason) = self.should_skip(dependency) {
            return UpdateResult::skip(dependency.clone(), reason);
        }

        if available_versions.is_empty() {
            return UpdateResult::skip(
                dependency.clone(),
                SkipReason::FetchFailed("no versions available".to_string()),
            );
        }

        // mise は同じツールの候補にベンダー違いの版が混ざる
        // (`mise ls-remote java` は 3000 件超のうち大半が `temurin-` /
        // `graalvm-community-` / `zulu-` などの接頭辞付き)。接頭辞を無視して
        // 最新を選ぶと `temurin-21` の利用者が `zulu-27` へ飛ばされるため、
        // 同じベンダー・OTP ビルドの候補だけに絞り、比較・書き戻しに使う数値部へ揃える。
        let mise_normalized;
        let available_versions = if dependency.language == Language::Mise {
            mise_normalized = mise_flavor_candidates(dependency, available_versions);
            if mise_normalized.is_empty() {
                return UpdateResult::skip(dependency.clone(), SkipReason::NoSuitableVersion);
            }
            mise_normalized.as_slice()
        } else {
            available_versions
        };

        let current = current_version_info(dependency, available_versions);
        let current_released_at = current.and_then(|info| info.released_at);

        // mise はバックエンドによって公開日を一切返さない。同じツール・同じ
        // flavor に日付付きの版が一つでもあれば、日付欠落を age の対象にする。
        // Java の Maven metadata は一覧に日付がなく、選択後に POM の日時を取得して
        // 判定し直す。Swift の tag も一覧に日付がないが、orchestrator が age の判定の前に
        // 候補の公開日を取得するので、ほかのレジストリと同じく日付のない版は候補にしない。
        let allow_undated = match dependency.language {
            Language::Mise => available_versions.iter().all(|v| v.released_at.is_none()),
            Language::Java => true,
            _ => false,
        };
        let mut before_age = self.candidates_before_age(dependency, available_versions);
        if let Some(requirement) = requires_python {
            retain_compatible_python_versions(dependency, requirement, &mut before_age);
        }
        let max_change = self.max_change_for(dependency);
        let cutoff = self.age_cutoff();
        // ここで更新幅を調べるのは、公開日不明で age を通らない版だけ。
        let unknown_newer = if cutoff.is_some() && !allow_undated {
            before_age
                .iter()
                .copied()
                .filter(|v| {
                    v.released_at.is_none()
                        && self
                            .filter
                            .age_exempt
                            .exemption(dependency.language, &dependency.name, v)
                            .is_none()
                        && max_change.as_ref().is_none_or(|limit| limit.allows(v))
                        && compare_dependency_versions(dependency, &v.version, dependency.version())
                            == std::cmp::Ordering::Greater
                })
                .max_by(|a, b| compare_dependency_versions(dependency, &a.version, &b.version))
        } else {
            None
        };
        let has_newer_before_age = before_age.iter().any(|info| {
            compare_dependency_versions(dependency, &info.version, dependency.version())
                == std::cmp::Ordering::Greater
        });
        let mut allowed = self.apply_age_filter(dependency, before_age, allow_undated);

        if allowed.is_empty() {
            if let Some(info) = unknown_newer {
                return UpdateResult::skip(
                    dependency.clone(),
                    SkipReason::ReleaseDateUnknown(info.version.clone()),
                );
            }
            if !has_newer_before_age && self.current_is_too_recent(dependency, current) {
                return UpdateResult::skip_with_optional_date(
                    dependency.clone(),
                    SkipReason::CurrentVersionTooRecent,
                    current_released_at,
                );
            }
            return UpdateResult::skip(dependency.clone(), SkipReason::NoSuitableVersion);
        }

        let excluded = apply_max_change_filter(dependency, &mut allowed, max_change);
        let result = select_latest_candidate(dependency, &allowed, excluded, current_released_at);
        let exemption = match &result {
            UpdateResult::Update { new_version, .. } => cutoff
                .and_then(|cutoff| {
                    allowed
                        .iter()
                        .find(|info| &info.version == new_version)
                        .filter(|info| info.released_at.is_none_or(|date| date > cutoff))
                })
                .and_then(|info| {
                    self.filter
                        .age_exempt
                        .exemption(dependency.language, &dependency.name, info)
                }),
            _ => None,
        };
        if matches!(
            &result,
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                ..
            }
        ) {
            if let Some(info) = unknown_newer {
                return UpdateResult::skip(
                    dependency.clone(),
                    SkipReason::ReleaseDateUnknown(info.version.clone()),
                );
            }
            if self.current_is_too_recent(dependency, current) {
                return UpdateResult::skip_with_optional_date(
                    dependency.clone(),
                    SkipReason::CurrentVersionTooRecent,
                    current_released_at,
                );
            }
        }
        result.with_age_exemption(exemption)
    }

    /// 確認できた現在版にも、候補と同じ cutoff と公開者免除を適用する。
    fn current_is_too_recent(
        &self,
        dependency: &Dependency,
        current: Option<&VersionInfo>,
    ) -> bool {
        let Some(cutoff) = self
            .filter
            .min_age
            .and_then(|age| crate::domain::cutoff_from(self.now, age))
        else {
            return false;
        };
        current.is_some_and(|info| {
            info.released_at.is_some()
                && !self.filter.age_exempt.admits(
                    dependency.language,
                    &dependency.name,
                    info,
                    cutoff,
                )
        })
    }

    /// 既定ではプレリリースを除外する。現在版がプレリリースなら全候補を残す。
    fn stable_candidates<'a>(
        &self,
        dependency: &Dependency,
        available_versions: &'a [VersionInfo],
    ) -> Vec<&'a VersionInfo> {
        let is_prerelease = |version: &str| is_language_prerelease(dependency.language, version);

        if is_prerelease(dependency.version()) {
            available_versions.iter().collect()
        } else {
            available_versions
                .iter()
                .filter(|v| !is_prerelease(&v.version))
                .collect()
        }
    }

    /// 公開期間の検査前に、バージョン制約を満たす候補。
    /// 公開日を必要になってから解決するレジストリが使う。
    pub(crate) fn candidates_before_age<'a>(
        &self,
        dependency: &Dependency,
        available_versions: &'a [VersionInfo],
    ) -> Vec<&'a VersionInfo> {
        let stable = self.stable_candidates(dependency, available_versions);
        let flavored = apply_java_flavor_filter(dependency, stable);
        let ranged = apply_range_upper_bound(dependency, flavored);
        apply_rejected_versions(dependency, ranged)
    }

    /// age の判定の前に公開日が要る、現在版より新しい候補。公開日を必要になってから取得する
    /// レジストリ (GitHub のタグ) が、judge の判定に要る版の公開日だけを取得するために使う。
    pub(crate) fn release_date_candidates(
        &self,
        dependency: &Dependency,
        available_versions: &[VersionInfo],
    ) -> ReleaseDateCandidates {
        let max_change = self.max_change_for(dependency);
        let newer = self
            .candidates_before_age(dependency, available_versions)
            .into_iter()
            .filter(|info| {
                compare_dependency_versions(dependency, &info.version, dependency.version()).is_gt()
            })
            .map(|info| {
                available_versions
                    .element_offset(info)
                    .expect("candidate borrowed from available_versions")
            });
        let (mut within, mut beyond): (Vec<_>, Vec<_>) = match max_change {
            None => (newer.collect(), Vec::new()),
            Some(limit) => newer.partition(|&index| limit.allows(&available_versions[index])),
        };
        let compare = candidate_order(dependency);
        within.sort_by(|&a, &b| compare(&available_versions[b], &available_versions[a]));
        beyond.sort_by(|&a, &b| {
            compare_dependency_versions(
                dependency,
                &available_versions[a].version,
                &available_versions[b].version,
            )
        });
        ReleaseDateCandidates { within, beyond }
    }

    /// age が有効なら、これより後に公開された版を候補にしない境界。
    pub(crate) fn age_cutoff(&self) -> Option<DateTime<Utc>> {
        self.filter
            .min_age
            .and_then(|age| crate::domain::cutoff_from(self.now, age))
    }

    pub(crate) fn age_exemptions(&self) -> &AgeExemptions {
        &self.filter.age_exempt
    }

    pub(crate) fn exempts_age(&self, dependency: &Dependency, version: &VersionInfo) -> bool {
        self.age_cutoff().is_some()
            && self
                .filter
                .age_exempt
                .exemption(dependency.language, &dependency.name, version)
                .is_some()
    }

    pub(crate) fn admits_age(&self, dependency: &Dependency, version: &VersionInfo) -> bool {
        !self
            .apply_age_filter(
                dependency,
                vec![version],
                dependency.language == Language::Java,
            )
            .is_empty()
    }

    /// 表示のための候補。age だけを外し、書き換え可否を含む通常の judge を通す。
    /// 選択や書き込みには使わず、公開日不明の版から待機期限を作らない。
    pub(crate) fn age_waiting_candidates<'a>(
        &self,
        dependency: &Dependency,
        versions: &'a [VersionInfo],
    ) -> Vec<(&'a VersionInfo, DateTime<Utc>)> {
        let Some(age) = self
            .filter
            .min_age
            .and_then(|age| chrono::Duration::from_std(age).ok())
        else {
            return Vec::new();
        };
        let mut filter = self.filter.clone();
        filter.min_age = None;
        let without_age = Self::with_time(filter, self.now);
        self.release_date_candidates(dependency, versions)
            .within
            .into_iter()
            .map(|index| &versions[index])
            .filter(|info| !self.admits_age(dependency, info))
            .filter(|info| {
                without_age
                    .judge(dependency, std::slice::from_ref(*info))
                    .is_update()
            })
            .filter_map(|info| {
                let eligible_at = info.released_at?.checked_add_signed(age)?;
                (eligible_at > self.now).then_some((info, eligible_at))
            })
            .collect()
    }

    /// `min_age` が設定されていれば、現在時刻から逆算したリリース時刻以前のものだけを残す。
    fn apply_age_filter<'a>(
        &self,
        dependency: &Dependency,
        candidates: Vec<&'a VersionInfo>,
        allow_undated: bool,
    ) -> Vec<&'a VersionInfo> {
        let Some(min_age) = self.filter.min_age else {
            return candidates;
        };
        // カットオフ算出は domain::age の checked 実装に委ねる。
        // chrono の `DateTime` 範囲 (±262143 年) を超える age は `None` になり、
        // その場合は age 制約を無視して全候補を通す (panic させない)。
        let Some(min_release_time) = crate::domain::cutoff_from(self.now, min_age) else {
            return candidates;
        };
        candidates
            .into_iter()
            .filter(|v| {
                (allow_undated && v.released_at.is_none())
                    || self.filter.age_exempt.admits(
                        dependency.language,
                        &dependency.name,
                        v,
                        min_release_time,
                    )
            })
            .collect()
    }
}

/// Range 制約の上限を超える候補を除外する。
/// 例: `">=3.5.0,<4.0.0"` なら 4.0.0 以上を除外する。
fn apply_range_upper_bound<'a>(
    dependency: &Dependency,
    candidates: Vec<&'a VersionInfo>,
) -> Vec<&'a VersionInfo> {
    if dependency.version_spec.kind != VersionSpecKind::Range {
        return candidates;
    }
    let Some((upper_bound, inclusive)) =
        extract_upper_bound(&dependency.version_spec.raw, dependency.language)
    else {
        return candidates;
    };
    // 排他的な上限 `<V` は、V 自身がプレリリースでない限り V のプレリリースを含まない
    // (PEP 440・Composer・node-semver・Cargo の semver)。版の大小だけで比べると、上限と同じ版の
    // プレリリース (`<3` に対する 3.0.0rc1) が範囲内に見え、範囲外や充足できない制約を書く (#94)。
    // プレリリースかどうかは候補の絞り込みと同じ言語ごとの規則で決める。共通の判定では、
    // Composer の区切りのない `5.0.0beta1` や semver の `3.0.0-0` を見抜けない (#155)。
    let excludes_upper_prereleases = !inclusive
        && upper_bound_excludes_its_prereleases(dependency.language)
        && !is_language_prerelease(dependency.language, &upper_bound);
    candidates
        .into_iter()
        .filter(|v| {
            if excludes_upper_prereleases
                && is_language_prerelease(dependency.language, &v.version)
                && same_release_core(&v.version, &upper_bound)
            {
                return false;
            }
            match compare_dependency_versions(dependency, &v.version, &upper_bound) {
                std::cmp::Ordering::Less => true,
                std::cmp::Ordering::Equal => inclusive,
                std::cmp::Ordering::Greater => false,
            }
        })
        .collect()
}

/// エコシステムの規則でプレリリースかを判定する。安定版の利用者の候補の絞り込み
/// (`UpdateJudge::stable_candidates`) と範囲の上限 (`apply_range_upper_bound`) が共有する。
fn is_language_prerelease(language: Language, version: &str) -> bool {
    match language {
        Language::Node | Language::Rust | Language::Go | Language::Swift => {
            version_info::is_semver_prerelease_version(version)
        }
        Language::Python => version_info::is_python_prerelease_version(version),
        Language::Ruby => version_info::is_ruby_prerelease_version(version),
        Language::NuGet => version.contains('-'),
        Language::Php => version_info::is_composer_prerelease_version(version),
        Language::Java => version_info::is_maven_prerelease_version(version),
        Language::Mise => is_prerelease_version(version),
    }
}

/// 排他的な上限 `<V` が V のプレリリースを含まない言語。RubyGems と Maven は、版の順序の
/// とおり `3.0.0.rc1 < 3.0` を範囲内とする。
fn upper_bound_excludes_its_prereleases(language: Language) -> bool {
    matches!(
        language,
        Language::Python | Language::Php | Language::Node | Language::Rust
    )
}

/// 数値の部分 (末尾の 0 を除く) が同じか。`3` と `3.0.0rc1` / `3.0` と `3.0.0-RC2` は同じ。
fn same_release_core(a: &str, b: &str) -> bool {
    let core = |version: &str| {
        let mut core = version_info::numeric_core(version);
        while core
            .last()
            .is_some_and(|segment| *segment == Default::default())
        {
            core.pop();
        }
        core
    };
    core(a) == core(b)
}

fn matches_rejected_version(dependency: &Dependency, candidate: &str, rejected: &str) -> bool {
    let rejected = rejected.trim();
    if rejected.is_empty() {
        return false;
    }

    if rejected == "+" {
        return true;
    }

    if let Some(prefix) = rejected.strip_suffix('+') {
        return candidate.starts_with(prefix);
    }

    if let Some(captures) = MAVEN_RANGE_RE.captures(rejected) {
        let lower = captures.get(2).map(|value| value.as_str());
        let upper = captures.get(3).map(|value| value.as_str());
        let lower_inclusive = captures.get(1).map(|value| value.as_str()) == Some("[");
        let upper_inclusive = captures.get(4).map(|value| value.as_str()) == Some("]");

        let above_lower = lower.is_none_or(|bound| {
            match compare_dependency_versions(dependency, candidate, bound) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Equal => lower_inclusive,
                std::cmp::Ordering::Less => false,
            }
        });
        let below_upper = upper.is_none_or(|bound| {
            match compare_dependency_versions(dependency, candidate, bound) {
                std::cmp::Ordering::Less => true,
                std::cmp::Ordering::Equal => upper_inclusive,
                std::cmp::Ordering::Greater => false,
            }
        });
        return above_lower && below_upper;
    }

    if dependency.language == Language::Go {
        return compare_dependency_versions(dependency, candidate, rejected)
            == std::cmp::Ordering::Equal;
    }

    candidate == rejected
}

/// Gradle rich version の `reject` で指定された候補を除外する。
fn apply_rejected_versions<'a>(
    dependency: &Dependency,
    candidates: Vec<&'a VersionInfo>,
) -> Vec<&'a VersionInfo> {
    if dependency.version_spec.rejected_versions.is_empty() {
        return candidates;
    }

    candidates
        .into_iter()
        .filter(|candidate| {
            !dependency
                .version_spec
                .rejected_versions
                .iter()
                .any(|rejected| matches_rejected_version(dependency, &candidate.version, rejected))
        })
        .collect()
}

/// `--max-change` の上限と、候補間で共有する現在版の数値コア。
struct ChangeLimit {
    max: ChangeLevel,
    current: [NumericIdentifier; 3],
}

impl ChangeLimit {
    /// 比較不能・同一バージョンの候補は通す。
    fn allows(&self, candidate: &VersionInfo) -> bool {
        ChangeLevel::from_core(&self.current, &candidate.version)
            .is_none_or(|level| level <= self.max)
    }
}

/// age を通った候補をその場で絞り、現在版より新しい版を除外した場合だけ上限を返す。
fn apply_max_change_filter(
    dependency: &Dependency,
    candidates: &mut Vec<&VersionInfo>,
    max_change: Option<ChangeLimit>,
) -> Option<ChangeLevel> {
    let limit = max_change?;
    let mut excluded_newer = false;
    candidates.retain(|v| {
        if limit.allows(v) {
            return true;
        }
        excluded_newer = excluded_newer
            || compare_dependency_versions(dependency, &v.version, dependency.version()).is_gt();
        false
    });
    excluded_newer.then_some(limit.max)
}

/// mise の候補バージョンを、現在版と同じベンダー接頭辞のものだけに絞り、
/// 数値部 (`temurin-21.0.9` → `21.0.9`) へ正規化する。
///
/// 依存側の接頭辞は `VersionSpec::prefix` に入っている
/// (`temurin-` / `prefix:temurin-` / `prefix:`)。`prefix:` は mise の
/// 「前方一致セレクタ」であってベンダー名ではないので取り除いてから比較する。
///
/// 正規化後の値は判定・書き戻しの両方で使われる。書き戻し時は各パーサが
/// マニフェスト上の元の表記から接頭辞を復元するため、ここで数値部へ揃えても
/// `temurin-` が失われることはない。
/// 同一座標で並行公開される Java の変種 (flavor) マーカーを返す。
///
/// `-jre` / `-android` は「安定版 qualifier」なのでプレリリース判定には掛からず、
/// Gradle の version ordering では非数値どうしが辞書順で比較されるため
/// 同一数値版なら必ず `jre > android` になる。
fn java_flavor_marker(version: &str) -> Option<&str> {
    static FLAVOR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)[.-](android|jre[0-9]*|jdk[0-9]+|groovy-[0-9.]+|(?:[0-9.x]+-)?compat)$",
        )
        .unwrap()
    });
    FLAVOR.captures(version)?.get(1).map(|part| part.as_str())
}

/// 年月日で始まる古いビルド番号を、通常のメジャー番号と比較しない。
fn maven_date_build(version: &str) -> bool {
    let head = version.split(['.', '-']).next().unwrap_or_default();
    head.len() == 8
        && head.bytes().all(|b| b.is_ascii_digit())
        && chrono::NaiveDate::parse_from_str(head, "%Y%m%d").is_ok()
}

/// 現在版が flavor 付きなら、同じ flavor の候補だけを残す。
///
/// Guava は同じ `com.google.guava:guava` 座標へ JRE 版 (`33.4.0-jre`) と Android 版
/// (`33.4.0-android`) を公開しており、Android では `-android` を使うことが公式に
/// 求められている。絞り込まないと `33.4.0-android` の利用者が同一数値版の `-jre` へ
/// 黙って乗り換えられる (数値コアが同じなので `--max-change patch` でも素通りする)。
/// mise のベンダー接頭辞 (`temurin-` / `zulu-`) と同型の対策。
///
/// 「qualifier が一致するものだけ残す」という一般化はできない
/// (`5.0.0.RELEASE` → `5.3.9` のように qualifier が消える正当な系列を全滅させる) ため、
/// 既知の flavor マーカーだけを対象にする。同じ flavor の候補が 1 件も無ければ空を返し、
/// 後段で `NoSuitableVersion` として止める (別 flavor へ乗り換えない)。
fn apply_java_flavor_filter<'a>(
    dependency: &Dependency,
    candidates: Vec<&'a VersionInfo>,
) -> Vec<&'a VersionInfo> {
    if dependency.language != Language::Java {
        return candidates;
    }
    let current = dependency.version();
    let flavor = java_flavor_marker(current);
    let date_build = maven_date_build(current);
    candidates
        .into_iter()
        .filter(|v| {
            if v.version.starts_with(['.', '-', '_'])
                || (!date_build && maven_date_build(&v.version))
            {
                return false;
            }
            match (flavor, java_flavor_marker(&v.version)) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                (None, None) => true,
                _ => false,
            }
        })
        .collect()
}

fn retain_compatible_python_versions(
    dependency: &Dependency,
    requirement: &pep440_rs::VersionSpecifiers,
    candidates: &mut Vec<&VersionInfo>,
) {
    let compatible = |info: &VersionInfo| {
        info.version
            .parse()
            .is_ok_and(|version| requirement.contains(&version))
    };
    if dependency.version_spec.kind == VersionSpecKind::Prefix {
        // 部分指定は同じ系列の最新版に解決される。3.14.10 を選んでも、書き込む
        // 「3.14」が範囲外の 3.14.11 を選ぶなら、その系列には進めない。
        let mut latest = std::collections::HashMap::<String, &VersionInfo>::new();
        for &candidate in candidates.iter() {
            if let Some(selector) = dependency
                .version_spec
                .try_format_updated(&candidate.version)
            {
                let entry = latest.entry(selector).or_insert(candidate);
                if compare_dependency_versions(dependency, &candidate.version, &entry.version)
                    .is_gt()
                {
                    *entry = candidate;
                }
            }
        }
        latest.retain(|_, info| !compatible(info));
        candidates.retain(|info| {
            dependency
                .version_spec
                .try_format_updated(&info.version)
                .is_some_and(|selector| !latest.contains_key(&selector))
        });
    }
    candidates.retain(|info| compatible(info));
}

fn mise_flavor_candidates(dependency: &Dependency, versions: &[VersionInfo]) -> Vec<VersionInfo> {
    let flavor = dependency
        .version_spec
        .prefix
        .as_deref()
        .map(|prefix| prefix.strip_prefix("prefix:").unwrap_or(prefix))
        .unwrap_or("");

    versions
        .iter()
        .filter_map(|info| {
            let (prefix, core, suffix) = crate::parser::split_mise_flavor(&info.version)?;
            // バックエンドによってタグ先頭の v は省略される。ベンダーと OTP は一致が必要。
            let same_vendor = prefix == flavor || matches!((prefix, flavor), ("v", "") | ("", "v"));
            (same_vendor && suffix == dependency.version_spec.suffix.as_deref())
                .then(|| VersionInfo::with_released_at(core, info.released_at))
        })
        .collect()
}

pub fn compare_dependency_versions(
    dependency: &Dependency,
    a: &str,
    b: &str,
) -> std::cmp::Ordering {
    compare_language_versions(dependency.language, a, b)
}

/// 候補の比較と複数上限の選択に、同じエコシステムの順序を使う。
fn compare_language_versions(language: Language, a: &str, b: &str) -> std::cmp::Ordering {
    match language {
        Language::Node | Language::Rust | Language::Go | Language::Swift => {
            version_info::compare_semver_versions(a, b)
        }
        Language::Python => version_info::compare_python_versions(a, b),
        Language::Ruby => version_info::compare_ruby_versions(a, b),
        Language::NuGet => crate::parser::nuget::compare(a, b),
        Language::Php => version_info::compare_composer_versions(a, b),
        // mise のバージョンはバックエンドごとに体系が違い、semver とは限らない
        // (java の `26.0.2.1`、python の `3.15.0rc1` / `3.15-dev` など)。
        // Gradle の version ordering は「数値と英字を分割し、数値は数値として、
        // qualifier は既知の順序で比較する」汎用規則なので、semver 厳格パースが
        // 失敗する版でも破綻せずに順序を付けられる。
        Language::Java | Language::Mise => version_info::compare_gradle_versions(a, b),
    }
}

/// 順序が等しいだけの別ビルドから、現在版の日付を借りない。
///
/// `a` は一覧の版、`b` はマニフェストの現在版。semver の言語では、現在版に build metadata が
/// 書かれていなければ、build metadata を除いた優先順位が等しい版を同じリリースとみなす
/// (crates.io の toml は `1.2.0+spec-1.1.0` で公開され、Cargo.toml には `1.2.0` と書く。#149)。
/// 該当する版が複数あれば、呼び出し元 (`current_version_info`) が決めない。
fn is_same_release(dependency: &Dependency, a: &str, b: &str) -> bool {
    match dependency.language {
        Language::Python => matches!(
            (a.parse::<pep440_rs::Version>(), b.parse::<pep440_rs::Version>()),
            (Ok(a), Ok(b)) if a == b
        ),
        Language::Node
        | Language::Rust
        | Language::Go
        | Language::Swift
        | Language::Php
        | Language::Mise => {
            let (a, b) = (
                version_info::strip_ascii_v_prefix(a),
                version_info::strip_ascii_v_prefix(b),
            );
            match (semver::Version::parse(a), semver::Version::parse(b)) {
                (Ok(a), Ok(b)) => {
                    a == b
                        || (b.build.is_empty() && a.cmp_precedence(&b) == std::cmp::Ordering::Equal)
                }
                _ => a == b,
            }
        }
        Language::NuGet => crate::parser::nuget::compare(a, b).is_eq(),
        Language::Ruby | Language::Java => false,
    }
}

/// 絞り込み前の一覧から、完全一致を優先し、一意な安全な別表記だけを許す。
pub(crate) fn current_version_info<'a>(
    dependency: &Dependency,
    versions: &'a [VersionInfo],
) -> Option<&'a VersionInfo> {
    if matches!(
        dependency.version_spec.kind,
        VersionSpecKind::Wildcard | VersionSpecKind::Prefix | VersionSpecKind::Any
    ) {
        return None;
    }
    let current = dependency.version();
    if let Some(exact) = versions.iter().find(|info| info.version == current) {
        return Some(exact);
    }
    let mut aliases = versions
        .iter()
        .filter(|info| is_same_release(dependency, &info.version, current));
    let first = aliases.next()?;
    aliases.next().is_none().then_some(first)
}

/// 現在版がプレリリースかどうかは、候補の比較を始める前に一度だけ調べる。
fn candidate_order(
    dependency: &Dependency,
) -> impl Fn(&VersionInfo, &VersionInfo) -> std::cmp::Ordering + '_ {
    let prefer_stable = is_language_prerelease(dependency.language, dependency.version());
    move |a, b| {
        let compare = |x: &str, y: &str| compare_dependency_versions(dependency, x, y);
        if !prefer_stable {
            return compare(&a.version, &b.version);
        }
        let stable_upgrade = |v: &VersionInfo| {
            compare(&v.version, dependency.version()).is_gt()
                && !is_language_prerelease(dependency.language, &v.version)
        };
        stable_upgrade(a)
            .cmp(&stable_upgrade(b))
            .then_with(|| compare(&a.version, &b.version))
    }
}

/// 最新候補を選び、ダウングレード防止・更新先制約フォーマット可否を判定して結果を返す。
fn select_latest_candidate(
    dependency: &Dependency,
    allowed: &[&VersionInfo],
    excluded: Option<ChangeLevel>,
    current_released_at: Option<DateTime<Utc>>,
) -> UpdateResult {
    // 許された版がない場合も、表記が変わらない場合 (4.x に対する 5.0.0 など、#106) も、
    // 上限で現在版より新しい版を除外したときだけ ChangeLevelLimited と報告する。
    let unchanged = || match excluded {
        Some(max) => UpdateResult::skip(dependency.clone(), SkipReason::ChangeLevelLimited(max)),
        None => UpdateResult::skip_already_latest_with_optional_date(
            dependency.clone(),
            current_released_at,
        ),
    };
    // 現在版より新しい安定版を優先し、なければ次のプレリリースも候補に残す。
    let compare = candidate_order(dependency);
    let Some(latest) = allowed.iter().max_by(|a, b| compare(a, b)) else {
        return unchanged();
    };

    // 現在版が最新以上ならダウングレードを防いでスキップする
    if compare_dependency_versions(dependency, dependency.version(), &latest.version)
        != std::cmp::Ordering::Less
    {
        return unchanged();
    }

    // 更新先の文字列表現を安全に組み立てられない制約は更新対象にしない。
    // 書き込みと同じ表記 (Rust は build metadata を落とす) で整形する (#157)
    let Some(formatted) = dependency
        .version_spec
        .try_format_updated(dependency.language.manifest_version(&latest.version))
    else {
        return UpdateResult::skip(
            dependency.clone(),
            SkipReason::ParseError("constraint cannot be updated safely".to_string()),
        );
    };

    // 書き換え結果が現在の raw と同一なら、マニフェスト上は何も変わらない
    // phantom update (例: Wildcard `1.x` の範囲内に最新版がある場合)。
    // writer が no-op なのに毎回「更新あり」と報告し続けないよう AlreadyLatest にする。
    if formatted == dependency.version_spec.raw {
        return unchanged();
    }

    UpdateResult::update_with_optional_date(dependency.clone(), &latest.version, latest.released_at)
}

#[cfg(test)]
mod tests {
    #[test]
    fn verified_publisher_exempts_only_age_and_marks_selected_version() {
        let now = fixed_time();
        let mut filter = UpdateFilter::new()
            .with_min_age(Duration::from_secs(14 * 86400))
            .with_max_change(crate::domain::ChangeLevel::Minor);
        filter.age_exempt.github = vec!["example-dev".into()];
        let judge = UpdateJudge::with_time(filter, now);
        let dep = make_dependency("library", "1.0.0", Language::Rust, false);
        let trusted = |version| {
            let mut info = make_version_info_at(version, now - chrono::Duration::days(1));
            info.publisher = PublisherEvidence::GithubUser {
                login: "example-dev".into(),
            };
            info
        };
        let versions = vec![
            make_version_info_at("1.0.0", now - chrono::Duration::days(30)),
            trusted("1.1.0"),
            trusted("2.0.0"),
            trusted("1.2.0-beta.1"),
            make_version_info_at("1.2.0", now - chrono::Duration::days(1)),
        ];
        let result = judge.judge(&dep, &versions);
        match result {
            UpdateResult::Update {
                new_version,
                age_exemption,
                ..
            } => {
                assert_eq!(new_version, "1.1.0");
                assert_eq!(age_exemption.unwrap().identity, "github:example-dev");
            }
            other => panic!("{other:?}"),
        }
        let pinned = make_dependency("library", "1.0.0", Language::Rust, true);
        assert!(matches!(
            judge.judge(&pinned, &versions),
            UpdateResult::Skip {
                reason: SkipReason::Pinned,
                ..
            }
        ));
        let mut range = dep;
        range.version_spec =
            crate::domain::VersionSpec::new(VersionSpecKind::Range, ">=1.0.0 <1.1.0", "1.0.0");
        assert!(judge.judge(&range, &versions).is_skip());
    }

    use super::*;
    use crate::domain::{Language, VersionSpec, VersionSpecKind};
    use chrono::TimeZone;
    use std::time::Duration;

    /// `<=` の部分バージョンを包含上限として読むエコシステム (PEP 440 / RubyGems /
    /// Composer) を代表して Python で評価するテスト用ラッパ。
    /// Cargo / npm は同じ表記が系列全体を指すので、その挙動は
    /// `test_extract_upper_bound_partial_lte_covers_series` で別途検証する。
    fn extract_upper_bound(raw: &str) -> Option<(String, bool)> {
        super::extract_upper_bound(raw, Language::Python)
    }

    fn make_dependency(name: &str, version: &str, language: Language, pinned: bool) -> Dependency {
        let kind = if pinned {
            VersionSpecKind::Exact
        } else {
            VersionSpecKind::Caret
        };
        let spec = if pinned {
            VersionSpec::new(kind, version, version)
        } else {
            VersionSpec::new(kind, format!("^{}", version), version).with_prefix("^")
        };
        Dependency::new(name, spec, false, language)
    }

    fn make_version_info(version: &str, days_ago: i64) -> VersionInfo {
        let released_at = Utc::now() - chrono::Duration::days(days_ago);
        VersionInfo::new(version, released_at)
    }

    #[test]
    fn updates_stay_with_the_release_line_and_build_target() {
        let judge = UpdateJudge::new(UpdateFilter::new().with_include_pinned(true));
        for (language, current, wrong, expected) in [
            (Language::Java, "3.2.2", "20040902.021138", "3.2.3"),
            (Language::Java, "5.2.5", ".8.2", "5.3.0"),
            (Language::Java, "12.4.2.jre8", "13.6.3.jre11", "13.6.3.jre8"),
            (Language::Java, "1.18.16-jdk5", "1.18.18", "1.18.17-jdk5"),
            (Language::Java, "0.8.0", "0.9.1-0.6.x-compat", "0.9.1"),
            (Language::Node, "1.0.0-rc.1", "2.0.0-alpha.1", "1.0.0"),
        ] {
            let dep = make_dependency("example", current, language, true);
            let versions = [wrong, expected].map(|v| make_version_info(v, 30));
            let result = judge.judge(&dep, &versions);
            assert!(
                matches!(&result, UpdateResult::Update { new_version, .. } if new_version == expected),
                "{current} {result:?}"
            );
        }
    }

    fn fixed_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2024, 6, 1, 12, 0, 0).unwrap()
    }

    fn make_version_info_at(version: &str, date: DateTime<Utc>) -> VersionInfo {
        VersionInfo::new(version, date)
    }

    #[test]
    fn range_audit_preserves_qualified_upper_bounds() {
        use crate::parser::{
            PhpVersionParser, PythonVersionParser, RubyVersionParser, VersionParser,
        };

        let cases = [
            (
                Language::Python,
                ">=1.0rc1,<1.0rc3",
                vec!["1.0rc1", "1.0rc2", "1.0rc4"],
                "1.0rc2",
            ),
            (
                Language::Php,
                ">=2.0.0RC1 <2.0.0RC3",
                vec!["2.0.0RC1", "2.0.0RC2", "2.0.0RC4"],
                "2.0.0RC2",
            ),
            (
                Language::Php,
                ">=1.0.0 <=1.0.0p2",
                vec!["1.0.0", "1.0.0p1", "1.0.0p2", "1.0.0p3"],
                "1.0.0p2",
            ),
            (
                Language::Php,
                ">=0.8.0 <1.0.0p2 <1.0.0",
                vec!["0.8.0", "0.9.0", "1.0.0", "1.0.0p1"],
                "0.9.0",
            ),
            (
                Language::Ruby,
                ">=1.0.a, <=1.0.x",
                vec!["1.0.a", "1.0.w", "1.0.z", "1.0"],
                "1.0.w",
            ),
        ];
        for (language, raw, available, expected) in cases {
            let spec = match language {
                Language::Python => PythonVersionParser.parse(raw),
                Language::Php => PhpVersionParser.parse(raw),
                Language::Ruby => RubyVersionParser.parse(raw),
                _ => unreachable!(),
            }
            .unwrap();
            let dep = Dependency::production("example", spec, language);
            let versions: Vec<_> = available
                .into_iter()
                .map(|version| make_version_info_at(version, fixed_time()))
                .collect();
            let result =
                UpdateJudge::with_time(UpdateFilter::new(), fixed_time()).judge(&dep, &versions);
            assert!(
                matches!(&result, UpdateResult::Update { new_version, .. } if new_version == expected),
                "{raw}: {result:?}"
            );
            assert!(dep.version_spec.format_updated(expected).contains(expected));
        }
    }

    /// Issue #99: 比較子の組の中の `^` / `~` / `~>` / x-range / 裸の版が持つ暗黙の上限も上限として
    /// 扱い、書き込む範囲が空集合にならない版を選ぶ。以前は明示的な `<` / `<=` だけを読み、
    /// `>=1.2.5 ^1.2.0` を `>=2.0.0 ^1.2.0` (空集合) に書き換えていた。
    #[test]
    fn implicit_upper_bounds_inside_comparator_sets_limit_the_update() {
        let available = ["1.2.5", "1.2.9", "1.3.0", "1.9.0", "2.0.0"];
        let versions: Vec<_> = available
            .into_iter()
            .map(|version| make_version_info_at(version, fixed_time()))
            .collect();
        for (language, raw, expected, written) in [
            (Language::Node, ">=1.2.5 ^1.2.0", "1.9.0", ">=1.9.0 ^1.2.0"),
            (Language::Php, ">=1.2.5 ^1.2", "1.9.0", ">=1.9.0 ^1.2"),
            (
                Language::Rust,
                ">=1.2.5, ~1.2, <2.0",
                "1.2.9",
                ">=1.2.9, ~1.2, <2.0",
            ),
            (Language::Node, ">=1.2.5 ~1.2", "1.2.9", ">=1.2.9 ~1.2"),
            (Language::Php, ">=1.2.5 ~1.2", "1.9.0", ">=1.9.0 ~1.2"),
            (
                Language::Ruby,
                ">= 1.2.5, ~> 1.2.0, < 3.0",
                "1.2.9",
                ">= 1.2.9, ~> 1.2.0, < 3.0",
            ),
            (
                Language::Rust,
                ">=1.2.5, 1.3, <3",
                "1.9.0",
                ">=1.9.0, 1.3, <3",
            ),
            // 置き換わる先頭の `^` は新しい版の `^` になるので、その上限では絞らない
            (Language::Node, "^1.2.5 <3.0.0", "2.0.0", "^2.0.0 <3.0.0"),
        ] {
            let spec = crate::parser::get_parser(language)
                .parse(raw)
                .unwrap_or_else(|| panic!("{raw} ({language:?})"));
            assert_eq!(spec.kind, VersionSpecKind::Range, "{raw} ({language:?})");
            let dep = Dependency::production("example", spec, language);
            let result =
                UpdateJudge::with_time(UpdateFilter::new(), fixed_time()).judge(&dep, &versions);
            assert!(
                matches!(&result, UpdateResult::Update { new_version, .. } if new_version == expected),
                "{raw} ({language:?}): {result:?}"
            );
            assert_eq!(
                dep.version_spec.try_format_updated(expected).as_deref(),
                Some(written),
                "{raw} ({language:?})"
            );
        }
    }

    /// Issue #106: 書き換えの要らない指定 (ワイルドカード・RubyGems の `~>`・mise の部分版) でも、
    /// `--max-change` で除外した新しい版があれば `max-change=<LEVEL>` と報告する。以前は
    /// 書き換え後の表記が同じなら、除外した版を見ずに `latest` と報告していた。
    #[test]
    fn unchanged_specs_report_versions_excluded_by_max_change() {
        use crate::domain::ChangeLevel;
        for (language, raw, available, max) in [
            (
                Language::Node,
                "4.x",
                vec!["4.17.21", "5.0.0"],
                ChangeLevel::Minor,
            ),
            (
                Language::Ruby,
                "~> 7.1",
                vec!["7.1.4", "7.2.0"],
                ChangeLevel::Patch,
            ),
            (
                Language::Mise,
                "22",
                vec!["22.11.0", "24.0.0"],
                ChangeLevel::Minor,
            ),
        ] {
            let spec = crate::parser::get_parser(language).parse(raw).unwrap();
            let dep = Dependency::production("example", spec, language);
            let versions: Vec<_> = available
                .into_iter()
                .map(|version| make_version_info_at(version, fixed_time()))
                .collect();
            let limited =
                UpdateJudge::with_time(UpdateFilter::new().with_max_change(max), fixed_time())
                    .judge(&dep, &versions);
            assert!(
                matches!(
                    &limited,
                    UpdateResult::Skip { reason: SkipReason::ChangeLevelLimited(level), .. } if *level == max
                ),
                "{raw} ({language:?}): {limited:?}"
            );
            // 除外した版がなければ、これまでどおり latest
            let latest_only: Vec<_> = versions.into_iter().take(1).collect();
            let latest =
                UpdateJudge::with_time(UpdateFilter::new().with_max_change(max), fixed_time())
                    .judge(&dep, &latest_only);
            assert!(
                matches!(
                    &latest,
                    UpdateResult::Skip {
                        reason: SkipReason::AlreadyLatest,
                        ..
                    }
                ),
                "{raw} ({language:?}): {latest:?}"
            );
        }
    }

    #[test]
    fn range_audit_large_release_prefix_retains_its_upper_bound() {
        use crate::parser::{PythonVersionParser, VersionParser};

        let raw = "==18446744073709551616.1.*";
        let spec = PythonVersionParser.parse(raw).unwrap();
        let dep = Dependency::production("example", spec, Language::Python);
        let versions: Vec<_> = [
            "18446744073709551616.1.0",
            "18446744073709551616.1.9",
            "18446744073709551617.0.1",
        ]
        .into_iter()
        .map(|version| make_version_info_at(version, fixed_time()))
        .collect();

        // 同じ prefix 内の版しか許さないため、制約の書き換えは発生しない。
        let result =
            UpdateJudge::with_time(UpdateFilter::new(), fixed_time()).judge(&dep, &versions);
        assert!(
            matches!(
                result,
                UpdateResult::Skip {
                    reason: SkipReason::AlreadyLatest,
                    ..
                }
            ),
            "{result:?}"
        );
    }

    #[test]
    fn range_audit_upper_bound_keeps_the_entire_version_token() {
        for (raw, language, expected, inclusive) in [
            (">=1.0rc1,<1.0rc3", Language::Python, "1.0rc3", false),
            (">=1.0,<=1.0_post2", Language::Python, "1.0_post2", true),
            (">=1.0,<1.0.dev3", Language::Python, "1.0.dev3", false),
            (">=1!1.0,<1!2.0rc1", Language::Python, "1!2.0rc1", false),
            (">=1.0.0 <=2.0.0p2", Language::Php, "2.0.0p2", true),
            (">=1.0.0 <2.0.0_beta1", Language::Php, "2.0.0_beta1", false),
            (">=1.0 <2.x", Language::Node, "2", false),
            (">=1.0 <2.*", Language::Node, "2", false),
            (">=1.0.x, <1.0.z", Language::Ruby, "1.0.z", false),
            (">=1.0.a, <=1.0.x", Language::Ruby, "1.0.x", true),
            ("1.0.0 - 2.0.0RC1", Language::Php, "2.0.0RC1", true),
            (
                "1.0.0 - 2.0.0-rc.1+build.2",
                Language::Node,
                "2.0.0-rc.1+build.2",
                true,
            ),
            (
                "1.0.0..<2.0.0-rc.1+build.2",
                Language::Swift,
                "2.0.0-rc.1+build.2",
                false,
            ),
        ] {
            assert_eq!(
                super::extract_upper_bound(raw, language),
                Some((expected.into(), inclusive)),
                "{raw}"
            );
        }
    }

    #[test]
    fn range_audit_decimal_carry_and_invalid_prefixes() {
        for (prefix, expected) in [
            ("0", "1"),
            ("009", "10"),
            ("1.009", "1.10"),
            ("18446744073709551615", "18446744073709551616"),
            ("18446744073709551616.9", "18446744073709551616.10"),
            ("999999999999999999999", "1000000000000000000000"),
            ("2!999999999999999999999", "2!1000000000000000000000"),
        ] {
            assert_eq!(increment_release_prefix(prefix).as_deref(), Some(expected));
        }
        for invalid in ["", ".", "1.", "1..2", "1.rc1", "é", "1.２"] {
            assert_eq!(increment_release_prefix(invalid), None, "{invalid}");
        }
        for invalid in ["", "1a", "-1", "1.0", "２"] {
            assert_eq!(increment_decimal(invalid), None, "{invalid}");
        }
        for (raw, language, expected) in [
            (
                ">=1.0 <=18446744073709551615",
                Language::Node,
                "18446744073709551616",
            ),
            (
                "1.0 - 18446744073709551616.9",
                Language::Php,
                "18446744073709551616.10",
            ),
            (
                "~=18446744073709551616.1",
                Language::Python,
                "18446744073709551617",
            ),
        ] {
            assert_eq!(
                super::extract_upper_bound(raw, language),
                Some((expected.into(), false)),
                "{raw}"
            );
        }
    }

    #[test]
    fn current_release_date_is_not_borrowed_from_an_older_candidate() {
        let now = fixed_time();
        let current_date = now - chrono::Duration::days(2);
        let versions = vec![
            make_version_info_at("1.0.0", now - chrono::Duration::days(30)),
            make_version_info_at("2.0.0", current_date),
        ];
        for language in [Language::Node, Language::Rust] {
            let dep = make_dependency("library", "2.0.0", language, false);
            for max_change in [None, Some(crate::domain::ChangeLevel::Patch)] {
                let mut filter = UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400));
                filter.max_change = max_change;
                let result = UpdateJudge::with_time(filter, now).judge(&dep, &versions);
                match result {
                    UpdateResult::Skip {
                        reason,
                        released_at,
                        ..
                    } => {
                        assert_eq!(released_at, Some(current_date));
                        assert_eq!(reason.to_string(), "current version is newer than --age");
                    }
                    _ => panic!("Expected a current-version skip: {result:?}"),
                }
            }
        }
    }

    #[test]
    fn current_release_date_matching_keeps_release_identity() {
        let date = fixed_time() - chrono::Duration::days(30);
        let other_date = fixed_time() - chrono::Duration::days(2);
        let dated = |version: &str| VersionInfo::new(version, date);
        for language in [
            Language::Node,
            Language::Rust,
            Language::Go,
            Language::Swift,
            Language::Php,
            Language::Mise,
        ] {
            let dep = make_dependency("library", "1.0.0", language, false);
            for prefix in ["v", "V"] {
                let versions = [dated(&format!("{prefix}1.0.0"))];
                assert_eq!(
                    current_version_info(&dep, &versions).and_then(|info| info.released_at),
                    Some(date),
                    "{language:?} {prefix}"
                );
            }
            // 公開日が不明でも、表記が完全一致するものを優先する。
            let versions = [dated("v1.0.0"), VersionInfo::undated("1.0.0")];
            assert_eq!(
                current_version_info(&dep, &versions).unwrap().released_at,
                None
            );
            let versions = [dated("v1.0.0"), VersionInfo::new("1.0.0", other_date)];
            assert_eq!(
                current_version_info(&dep, &versions).unwrap().released_at,
                Some(other_date)
            );
            let versions = [dated("v1.0.0"), dated("V1.0.0")];
            assert!(
                current_version_info(&dep, &versions).is_none(),
                "{language:?}"
            );

            // マニフェストに build metadata を書いていなければ、一覧の build metadata 付きの
            // 唯一の版を同じリリースとみなす (#149。crates.io の toml は `+spec-1.1.0` 付きで出る)
            let versions = [dated("1.0.0+spec-1.1.0")];
            assert_eq!(
                current_version_info(&dep, &versions).and_then(|info| info.released_at),
                Some(date),
                "{language:?}"
            );
            let versions = [dated("1.0.0+a"), dated("1.0.0+b")];
            assert!(
                current_version_info(&dep, &versions).is_none(),
                "{language:?}"
            );

            let build_dep = make_dependency("library", "1.0.0+a", language, false);
            let versions = [dated("1.0.0+b")];
            assert!(
                current_version_info(&build_dep, &versions).is_none(),
                "{language:?}"
            );
            let versions = [dated("1.0.0+a"), VersionInfo::new("1.0.0+b", other_date)];
            assert_eq!(
                current_version_info(&build_dep, &versions)
                    .unwrap()
                    .released_at,
                Some(date)
            );
        }
        for language in [Language::Ruby, Language::Java] {
            for alias in ["v1.0.0", "1.0.0.0", "1.0.0.Final"] {
                let dep = make_dependency("library", "1.0.0", language, false);
                assert!(
                    current_version_info(&dep, &[dated(alias)]).is_none(),
                    "{language:?} {alias}"
                );
            }
        }
        for (current, alias) in [
            ("1.0", "1.0.0"),
            ("v1.0", "1.0"),
            ("1.0RC1", "1.0rc1"),
            ("1.0+CPU", "1.0+cpu"),
        ] {
            let dep = make_dependency("library", current, Language::Python, false);
            let versions = [dated(alias)];
            assert_eq!(
                current_version_info(&dep, &versions).unwrap().released_at,
                Some(date),
                "{current} {alias}"
            );
        }
        let dep = make_dependency("library", "1.0", Language::Python, false);
        assert!(current_version_info(&dep, &[dated("1.0.0"), dated("v1.0")]).is_none());
        let local_dep = make_dependency("library", "1.0+cpu", Language::Python, false);
        assert!(current_version_info(&local_dep, &[dated("1.0+cu118")]).is_none());
        assert!(current_version_info(&local_dep, &[dated("1.0")]).is_none());
    }

    #[test]
    fn current_release_date_is_absent_for_floating_specs_and_missing_versions() {
        let now = fixed_time();
        let versions = [make_version_info_at(
            "1.2.0",
            now - chrono::Duration::days(30),
        )];
        let judge = UpdateJudge::with_time(UpdateFilter::new(), now);
        for (kind, raw, current) in [
            (VersionSpecKind::Wildcard, "1.x", "1.0.0"),
            (VersionSpecKind::Wildcard, "==1.2.*", "1.2.0"),
            (VersionSpecKind::Prefix, "prefix:1", "1.2.0"),
            (VersionSpecKind::Any, "*", "1.2.0"),
        ] {
            let language = if raw.starts_with("==") {
                Language::Python
            } else {
                Language::Node
            };
            let dep = Dependency::new(
                "library",
                VersionSpec::new(kind, raw, current),
                false,
                language,
            );
            assert!(current_version_info(&dep, &versions).is_none(), "{raw}");
            if kind == VersionSpecKind::Wildcard {
                assert!(
                    matches!(
                        judge.judge(&dep, &versions),
                        UpdateResult::Skip {
                            reason: SkipReason::AlreadyLatest,
                            released_at: None,
                            ..
                        }
                    ),
                    "{raw}"
                );
            }
        }
        for max_change in [None, Some(crate::domain::ChangeLevel::Patch)] {
            let mut filter = UpdateFilter::new();
            filter.max_change = max_change;
            for current in ["1.3.0", "2.0.0"] {
                let dep = make_dependency("library", current, Language::Rust, false);
                assert!(matches!(
                    UpdateJudge::with_time(filter.clone(), now).judge(&dep, &versions),
                    UpdateResult::Skip {
                        reason: SkipReason::AlreadyLatest,
                        released_at: None,
                        ..
                    }
                ));
            }
        }
        let dep = make_dependency("library", "1.2.0", Language::Rust, false);
        let versions = [
            make_version_info_at("1.0.0", now - chrono::Duration::days(30)),
            VersionInfo::undated("1.2.0"),
        ];
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400)),
            now,
        );
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                released_at: None,
                ..
            }
        ));
    }

    #[test]
    fn current_release_age_boundaries_and_exemptions() {
        let now = fixed_time();
        let cutoff = now - chrono::Duration::days(7);
        let dep = make_dependency("library", "1.0.0", Language::Rust, false);
        for (date, age, exempt, expected) in [
            (
                cutoff,
                Some(Duration::from_secs(7 * 86400)),
                false,
                SkipReason::AlreadyLatest,
            ),
            (
                cutoff + chrono::Duration::seconds(1),
                Some(Duration::from_secs(7 * 86400)),
                false,
                SkipReason::CurrentVersionTooRecent,
            ),
            (now, None, false, SkipReason::AlreadyLatest),
            (now, Some(Duration::MAX), false, SkipReason::AlreadyLatest),
            (
                now,
                Some(Duration::from_secs(7 * 86400)),
                true,
                SkipReason::AlreadyLatest,
            ),
        ] {
            let mut filter = UpdateFilter::new();
            filter.min_age = age;
            filter.age_exempt.github = vec!["example-dev".into()];
            let mut current = make_version_info_at("1.0.0", date);
            if exempt {
                current.publisher = PublisherEvidence::GithubUser {
                    login: "example-dev".into(),
                };
            }
            let result = UpdateJudge::with_time(filter, now).judge(&dep, &[current]);
            assert!(
                matches!(result, UpdateResult::Skip { reason, released_at, .. } if reason == expected && released_at == Some(date)),
                "age={age:?} exempt={exempt}"
            );
        }
    }

    /// Issue #149: crates.io の版に build metadata が付いていても (`1.2.0+spec-1.1.0`)、
    /// Cargo.toml の `1.2.0` の現在版の公開日を使う。
    #[test]
    fn current_version_with_unwritten_build_metadata_keeps_its_release_date() {
        let now = fixed_time();
        let older = make_version_info_at("1.1.0+spec-1.1.0", now - chrono::Duration::days(60));
        let dep = make_dependency("toml", "1.2.0", Language::Rust, false);

        let mature = now - chrono::Duration::days(30);
        let versions = [
            older.clone(),
            make_version_info_at("1.2.0+spec-1.1.0", mature),
        ];
        let judge = UpdateJudge::with_time(UpdateFilter::new(), now);
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                released_at: Some(actual),
                ..
            } if actual == mature
        ));

        // 現在版が age より新しければ、latest ではなくそれを理由にする
        let young = now - chrono::Duration::days(2);
        let versions = [older, make_version_info_at("1.2.0+spec-1.1.0", young)];
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400)),
            now,
        );
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::CurrentVersionTooRecent,
                released_at: Some(actual),
                ..
            } if actual == young
        ));
    }

    #[test]
    fn current_release_age_empty_candidates_preserve_newer_candidate_reason() {
        let now = fixed_time();
        let date = now - chrono::Duration::days(2);
        let dep = make_dependency("library", "1.0.0", Language::Rust, false);
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400)),
            now,
        );
        let current = make_version_info_at("1.0.0", date);
        assert!(
            matches!(judge.judge(&dep, std::slice::from_ref(&current)), UpdateResult::Skip { reason: SkipReason::CurrentVersionTooRecent, released_at: Some(actual), .. } if actual == date)
        );
        let newer = make_version_info_at("1.1.0", now - chrono::Duration::days(1));
        assert!(matches!(
            judge.judge(&dep, &[current.clone(), newer.clone()]),
            UpdateResult::Skip {
                reason: SkipReason::NoSuitableVersion,
                released_at: None,
                ..
            }
        ));
        // 候補が空でない既存の経路を保持しても、age によるすべてのスキップが同じになるわけではない。
        let older = make_version_info_at("0.9.0", now - chrono::Duration::days(30));
        assert!(
            matches!(judge.judge(&dep, &[older, current, newer]), UpdateResult::Skip { reason: SkipReason::CurrentVersionTooRecent, released_at: Some(actual), .. } if actual == date)
        );
    }

    #[test]
    fn dated_patches_select_the_same_latest_version_with_or_without_a_limit() {
        let now = fixed_time();
        let dep = make_dependency("library", "1.0.0", Language::Node, false);
        let versions: Vec<_> = (0..1000)
            .map(|n| VersionInfo::new(format!("1.0.{n}"), now - chrono::Duration::days(14)))
            .collect();
        for max in [None, Some(ChangeLevel::Major), Some(ChangeLevel::Patch)] {
            let mut filter = UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400));
            filter.max_change = max;
            let judge = UpdateJudge::with_time(filter, now);
            assert_eq!(
                judge.max_change_for(&dep).is_some(),
                max == Some(ChangeLevel::Patch)
            );
            assert!(matches!(
                judge.judge(&dep, &versions),
                UpdateResult::Update { new_version, .. } if new_version == "1.0.999"
            ));
        }
    }

    #[test]
    fn unknown_dates_only_count_within_the_limit_and_without_an_exemption() {
        let now = fixed_time();
        let dep = make_dependency("library", "1.0.0", Language::Rust, false);
        let mut filter = UpdateFilter::new()
            .with_min_age(Duration::from_secs(7 * 86400))
            .with_max_change(ChangeLevel::Patch);
        filter.age_exempt.github = vec!["example-dev".into()];
        let judge = UpdateJudge::with_time(filter, now);
        let mut versions = vec![VersionInfo::undated("2.0.0")];
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::NoSuitableVersion,
                ..
            }
        ));
        versions.push(VersionInfo::new("1.0.0", now - chrono::Duration::days(14)));
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                ..
            }
        ));
        versions.extend(["1.0.2", "1.0.1", "1.0.3-rc.1"].map(VersionInfo::undated));
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip { reason: SkipReason::ReleaseDateUnknown(version), .. }
                if version == "1.0.2"
        ));

        // 免除された 2.0.0 は age を通るので、更新幅の上限による見送りになる。
        let publisher = PublisherEvidence::GithubUser {
            login: "example-dev".into(),
        };
        versions[0].publisher = publisher.clone();
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::ChangeLevelLimited(ChangeLevel::Patch),
                ..
            }
        ));
        versions[3].publisher = publisher;
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Update { new_version, released_at: None, age_exemption: Some(_), .. }
                if new_version == "1.0.1"
        ));
    }

    #[test]
    fn current_release_age_does_not_override_update_or_other_skip_reasons() {
        let now = fixed_time();
        let current_date = now - chrono::Duration::days(2);
        let older_date = now - chrono::Duration::days(30);
        let filter = UpdateFilter::new()
            .with_min_age(Duration::from_secs(7 * 86400))
            .with_max_change(crate::domain::ChangeLevel::Patch);
        let judge = UpdateJudge::with_time(filter, now);
        let dep = make_dependency("library", "2.0.0", Language::Rust, false);
        for older in [None, Some(make_version_info_at("1.0.0", older_date))] {
            let mut versions = vec![
                make_version_info_at("2.0.0", current_date),
                VersionInfo::undated("2.0.1"),
            ];
            versions.extend(older);
            assert!(
                matches!(judge.judge(&dep, &versions), UpdateResult::Skip { reason: SkipReason::ReleaseDateUnknown(version), released_at: None, .. } if version == "2.0.1")
            );
        }
        let versions = [
            make_version_info_at("2.0.0", current_date),
            make_version_info_at("3.0.0", older_date),
        ];
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::ChangeLevelLimited(crate::domain::ChangeLevel::Patch),
                ..
            }
        ));
        let versions = [
            make_version_info_at("2.0.0", current_date),
            make_version_info_at("2.0.1", older_date),
        ];
        assert!(
            matches!(judge.judge(&dep, &versions), UpdateResult::Update { new_version, released_at: Some(actual), .. } if new_version == "2.0.1" && actual == older_date)
        );

        let range = Dependency::new(
            "library",
            VersionSpec::new(VersionSpecKind::Range, ">=2.0.0, <3.0.0", "2.0.0"),
            false,
            Language::Rust,
        );
        assert!(
            matches!(judge.judge(&range, &[make_version_info_at("1.0.0", older_date), make_version_info_at("2.0.0", current_date)]), UpdateResult::Skip { reason: SkipReason::CurrentVersionTooRecent, released_at: Some(actual), .. } if actual == current_date)
        );
    }

    #[test]
    fn current_release_date_stays_with_mise_flavor() {
        let now = fixed_time();
        let date = now - chrono::Duration::days(2);
        let dep = Dependency::new(
            "java",
            VersionSpec::new(VersionSpecKind::Caret, "temurin-21.0.9", "21.0.9")
                .with_prefix("temurin-"),
            false,
            Language::Mise,
        );
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(Duration::from_secs(7 * 86400)),
            now,
        );
        let versions = [
            make_version_info_at("temurin-21.0.8", now - chrono::Duration::days(30)),
            make_version_info_at("temurin-21.0.9", date),
            make_version_info_at("zulu-21.0.9", now - chrono::Duration::days(60)),
        ];
        assert!(
            matches!(judge.judge(&dep, &versions), UpdateResult::Skip { reason: SkipReason::CurrentVersionTooRecent, released_at: Some(actual), .. } if actual == date)
        );
        assert!(matches!(
            judge.judge(&dep, &[versions[0].clone(), versions[2].clone()]),
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                released_at: None,
                ..
            }
        ));
    }

    #[test]
    fn test_judge_simple_update() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, false);
        let versions = vec![
            make_version_info("1.0.0", 100),
            make_version_info("1.1.0", 50),
            make_version_info("2.0.0", 10),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "2.0.0");
        }
    }

    /// 回帰テスト: JVM 系の milestone 版 (`-M1` / `.M3`) が安定版として採用され、
    /// 安定版利用者が milestone へ更新されていた (Java/PHP は semver 判定ではなく
    /// 識別子リストを使うため、`M<数字>` が prerelease として認識されていなかった)。
    #[test]
    fn test_judge_java_milestone_excluded_from_stable() {
        let judge = UpdateJudge::new(UpdateFilter::new());

        // AssertJ 実データ相当: 3.24.2 の利用者は 4.0.0-M1 ではなく 3.27.3 へ
        let dep = make_dependency("org.assertj:assertj-core", "3.24.2", Language::Java, false);
        let versions = vec![
            make_version_info("3.24.2", 400),
            make_version_info("3.27.3", 100),
            make_version_info("4.0.0-M1", 10),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update(), "{:?}", result);
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "3.27.3");
        }
    }

    /// 回帰テスト: Guava のように同一座標へ JRE 版と Android 版を並行公開している
    /// ライブラリでは、現在版と同じ flavor の候補だけを選ぶ。
    ///
    /// Gradle の version ordering は非数値どうしを辞書順で比較するため同一数値版なら
    /// 必ず `jre > android` になり、絞り込まないと `-android` の利用者が `-jre` へ
    /// 黙って乗り換えられていた (数値コアが同じなので `--max-change patch` でも止まらない)。
    /// Guava 公式は Android では `-android` を使うよう明記している。
    #[test]
    fn test_judge_java_flavor_is_preserved() {
        let judge = UpdateJudge::new(UpdateFilter::new());

        let dep = make_dependency(
            "com.google.guava:guava",
            "31.0-android",
            Language::Java,
            false,
        );
        let versions = vec![
            make_version_info("31.0-android", 400),
            make_version_info("33.4.0-android", 30),
            make_version_info("33.4.0-jre", 30),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update(), "{:?}", result);
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "33.4.0-android");
        }
    }

    /// 最新の android flavor を既に使っているなら、同一数値版の jre へは動かさない
    #[test]
    fn test_judge_java_flavor_already_latest_does_not_switch() {
        let judge = UpdateJudge::new(UpdateFilter::new());

        let dep = make_dependency(
            "com.google.guava:guava",
            "33.4.0-android",
            Language::Java,
            false,
        );
        let versions = vec![
            make_version_info("33.4.0-android", 30),
            make_version_info("33.4.0-jre", 30),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(!result.is_update(), "{:?}", result);
    }

    /// flavor マーカーを持たない依存は従来どおり全候補が対象。
    /// `.Final` のような JVM の安定版 qualifier を flavor と誤認しない。
    #[test]
    fn test_judge_java_without_flavor_is_unfiltered() {
        let judge = UpdateJudge::new(UpdateFilter::new());

        let dep = make_dependency(
            "org.hibernate:hibernate-core",
            "6.2.0.Final",
            Language::Java,
            false,
        );
        let versions = vec![
            make_version_info("6.2.0.Final", 400),
            make_version_info("6.4.4.Final", 30),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update(), "{:?}", result);
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "6.4.4.Final");
        }
    }

    /// 旧 Spring Boot のドット区切り milestone (`2.0.0.M1`) も除外する。
    /// 一方 `.Final` / `-jre` のような JVM の安定版 qualifier は候補に残す。
    #[test]
    fn test_judge_java_milestone_dot_form_and_stable_qualifiers() {
        let judge = UpdateJudge::new(UpdateFilter::new());

        let dep = make_dependency(
            "org.springframework:spring-core",
            "5.3.23",
            Language::Java,
            false,
        );
        let versions = vec![
            make_version_info("5.3.23", 400),
            make_version_info("6.2.8", 100),
            make_version_info("7.0.0.M1", 10),
        ];
        let result = judge.judge(&dep, &versions);
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "6.2.8");
        } else {
            panic!("更新されるべき: {:?}", result);
        }

        // 安定版 qualifier (`.Final`) は milestone 判定に巻き込まれない
        let dep = make_dependency("io.netty:netty-bom", "4.1.100.Final", Language::Java, false);
        let versions = vec![
            make_version_info("4.1.100.Final", 400),
            make_version_info("4.2.1.Final", 10),
        ];
        let result = judge.judge(&dep, &versions);
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "4.2.1.Final");
        } else {
            panic!("安定版 qualifier は更新されるべき: {:?}", result);
        }
    }

    /// 現在版が milestone なら、従来のプレリリース規則どおり候補に milestone を残す
    /// (milestone 利用者が次の milestone へ進めなくなるのを防ぐ)。
    #[test]
    fn test_judge_java_milestone_current_keeps_milestone_candidates() {
        let judge = UpdateJudge::new(UpdateFilter::new());

        let dep = make_dependency("org.junit:junit-bom", "5.13.0-M1", Language::Java, false);
        let versions = vec![
            make_version_info("5.13.0-M1", 100),
            make_version_info("5.13.0-M3", 10),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update(), "{:?}", result);
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "5.13.0-M3");
        }
    }

    #[test]
    fn test_judge_already_latest() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "2.0.0", Language::Node, false);
        let versions = vec![
            make_version_info("1.0.0", 100),
            make_version_info("2.0.0", 10),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip {
            reason,
            released_at,
            ..
        } = result
        {
            assert_eq!(reason, SkipReason::AlreadyLatest);
            // 現在版自身の日時を使う
            assert_eq!(released_at, versions[1].released_at);
        }
    }

    /// Issue #59: 公開日を後から取るレジストリが問い合わせる候補は、judge が選ぶ順
    /// (新しい順) に並び、現在版より新しく、`--max-change`・プレリリース・範囲の上限で
    /// 外れる版を含まない (外れる版の公開日は取りに行かない)。
    #[test]
    fn release_date_candidates_follow_the_judge_order_and_filters() {
        let versions: Vec<_> = ["0.9.0", "1.0.0", "1.1.0", "1.3.0-beta.1", "1.2.0", "2.0.0"]
            .map(VersionInfo::undated)
            .to_vec();
        let names = |judge: &UpdateJudge, dep: &Dependency| -> (Vec<String>, Vec<String>) {
            let candidates = judge.release_date_candidates(dep, &versions);
            let names = |list: Vec<usize>| -> Vec<String> {
                list.into_iter()
                    .map(|index| versions[index].version.clone())
                    .collect()
            };
            (names(candidates.within), names(candidates.beyond))
        };
        let dep = make_dependency("owner/library", "1.0.0", Language::Swift, false);
        let judge = UpdateJudge::new(UpdateFilter::new());
        assert_eq!(
            names(&judge, &dep),
            (vec!["2.0.0".into(), "1.2.0".into(), "1.1.0".into()], vec![])
        );
        let judge = UpdateJudge::new(
            UpdateFilter::new().with_max_change(crate::domain::ChangeLevel::Patch),
        );
        assert_eq!(
            names(&judge, &dep),
            (vec![], vec!["1.1.0".into(), "1.2.0".into(), "2.0.0".into()])
        );
        let judge = UpdateJudge::new(
            UpdateFilter::new().with_max_change(crate::domain::ChangeLevel::Minor),
        );
        assert_eq!(
            names(&judge, &dep),
            (vec!["1.2.0".into(), "1.1.0".into()], vec!["2.0.0".into()])
        );
        let dep = make_range_dependency("owner/library", "1.0.0..<1.2.0", "1.0.0", Language::Swift);
        let judge = UpdateJudge::new(UpdateFilter::new());
        assert_eq!(names(&judge, &dep), (vec!["1.1.0".into()], vec![]));
    }

    #[test]
    fn release_date_candidates_keep_distinct_indices_for_equal_versions() {
        let dep = make_dependency("example.com/lib", "1.0.0", Language::Go, false);
        let versions =
            ["1.2.0", "1.0.1", "1.2.0+build", "1.0.1", "1.1.0", "1.0.0"].map(VersionInfo::undated);
        let judge = UpdateJudge::new(
            UpdateFilter::new().with_max_change(crate::domain::ChangeLevel::Patch),
        );
        let candidates = judge.release_date_candidates(&dep, &versions);
        assert_eq!(candidates.within, [1, 3]);
        assert_eq!(candidates.beyond, [4, 0, 2]);
        let unrestricted =
            UpdateJudge::new(UpdateFilter::new()).release_date_candidates(&dep, &versions);
        assert_eq!(unrestricted.within, [0, 2, 4, 1, 3]);
        assert!(unrestricted.beyond.is_empty());
    }

    #[test]
    fn test_judge_semver_build_metadata_does_not_trigger_update() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let versions = vec![make_version_info("1.1.3+spec-1.1.0", 10)];

        for language in [
            Language::Node,
            Language::Rust,
            Language::Go,
            Language::Swift,
        ] {
            let dependency = make_dependency("package", "1.1.3", language, false);
            let result = judge.judge(&dependency, &versions);

            // build metadata の差だけでは更新しない。現在版は一覧の `1.1.3+spec-1.1.0` と
            // 同じリリースなので、その公開日を付ける (#149)
            assert!(matches!(
                result,
                UpdateResult::Skip {
                    reason: SkipReason::AlreadyLatest,
                    released_at,
                    ..
                } if released_at == versions[0].released_at
            ));
            assert!(versions[0].released_at.is_some());
        }
    }

    #[test]
    fn test_judge_skip_pinned() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, true);
        let versions = vec![make_version_info("2.0.0", 10)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::Pinned);
        }
    }

    /// 回帰テスト (#165): Cargo の `=1.0` は 1.0.x を許す範囲なので、--include-pinned でも
    /// 最新の 1.0.x の完全一致 (`=1.0.104`) へ書き換えない
    #[test]
    fn test_judge_cargo_partial_equal_is_not_rewritten_to_an_exact_pin() {
        use crate::parser::{RustVersionParser, VersionParser};

        let judge = UpdateJudge::new(UpdateFilter::new().with_include_pinned(true));
        let spec = RustVersionParser.parse("=1.0").unwrap();
        let dep = Dependency::new("anyhow", spec, false, Language::Rust);
        let versions = vec![
            make_version_info("1.0.0", 30),
            make_version_info("1.0.104", 20),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(
            matches!(
                result,
                UpdateResult::Skip {
                    reason: SkipReason::AlreadyLatest,
                    ..
                }
            ),
            "{result:?}"
        );
    }

    #[test]
    fn test_judge_include_pinned() {
        let filter = UpdateFilter::new().with_include_pinned(true);
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, true);
        let versions = vec![make_version_info("2.0.0", 10)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
    }

    #[test]
    fn test_judge_exclude_package() {
        let filter = UpdateFilter::new().with_exclude(vec!["lodash".to_string()]);
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, false);
        let versions = vec![make_version_info("2.0.0", 10)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::Excluded);
        }
    }

    #[test]
    fn test_judge_only_list() {
        let filter = UpdateFilter::new().with_only(vec!["express".to_string()]);
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, false);
        let versions = vec![make_version_info("2.0.0", 10)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::NotInOnlyList);
        }
    }

    #[test]
    fn test_judge_only_list_match() {
        let filter = UpdateFilter::new().with_only(vec!["lodash".to_string()]);
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, false);
        let versions = vec![make_version_info("2.0.0", 10)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
    }

    #[test]
    fn test_judge_language_filter() {
        let filter = UpdateFilter::new().with_languages(vec![Language::Python]);
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, false);
        let versions = vec![make_version_info("2.0.0", 10)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::LanguageFiltered);
        }
    }

    #[test]
    fn test_judge_language_filter_match() {
        let filter = UpdateFilter::new().with_languages(vec![Language::Node]);
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, false);
        let versions = vec![make_version_info("2.0.0", 10)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
    }

    #[test]
    fn test_judge_age_filter() {
        let now = fixed_time();
        let filter = UpdateFilter::new().with_min_age(Duration::from_secs(7 * 24 * 60 * 60)); // 7日
        let judge = UpdateJudge::with_time(filter, now);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, false);

        // 3日前の版は新しすぎる
        let recent = make_version_info_at("2.0.0", now - chrono::Duration::days(3));
        // 10日前の版は候補に含まれる
        let old = make_version_info_at("1.5.0", now - chrono::Duration::days(10));

        let versions = vec![old, recent];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            // 2.0.0 は新しすぎるため 1.5.0 に更新される
            assert_eq!(new_version, "1.5.0");
        }
    }

    #[test]
    fn test_judge_age_filter_no_suitable() {
        let now = fixed_time();
        let filter = UpdateFilter::new().with_min_age(Duration::from_secs(30 * 24 * 60 * 60)); // 30日
        let judge = UpdateJudge::with_time(filter, now);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, false);

        // すべて新しすぎて候補外
        let versions = vec![
            make_version_info_at("2.0.0", now - chrono::Duration::days(3)),
            make_version_info_at("1.5.0", now - chrono::Duration::days(10)),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::NoSuitableVersion);
        }
    }

    #[test]
    fn test_judge_no_versions() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, false);
        let versions: Vec<VersionInfo> = vec![];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert!(matches!(reason, SkipReason::FetchFailed(_)));
        }
    }

    #[test]
    fn test_should_skip_returns_none_for_normal() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, false);
        assert!(judge.should_skip(&dep).is_none());
    }

    #[test]
    fn test_should_skip_only_matches_manifest_name() {
        let filter = UpdateFilter::new().with_only(vec!["tokio_v1".to_string()]);
        let judge = UpdateJudge::new(filter);

        let dep =
            make_dependency("tokio", "1.0.0", Language::Rust, false).with_manifest_name("tokio_v1");
        assert!(judge.should_skip(&dep).is_none());
    }

    #[test]
    fn test_should_skip_exclude_matches_manifest_name() {
        let filter = UpdateFilter::new().with_exclude(vec!["tokio_v1".to_string()]);
        let judge = UpdateJudge::new(filter);

        let dep =
            make_dependency("tokio", "1.0.0", Language::Rust, false).with_manifest_name("tokio_v1");
        assert_eq!(judge.should_skip(&dep), Some(SkipReason::Excluded));
    }

    #[test]
    fn test_should_skip_only_takes_precedence_over_exclude() {
        let filter = UpdateFilter::new()
            .with_only(vec!["lodash".to_string()])
            .with_exclude(vec!["lodash".to_string()]);
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, false);
        assert!(judge.should_skip(&dep).is_none());
    }

    #[test]
    fn test_should_skip_returns_reason_for_pinned() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "1.0.0", Language::Node, true);
        assert_eq!(judge.should_skip(&dep), Some(SkipReason::Pinned));
    }

    #[test]
    fn test_should_skip_go_always_pinned_language() {
        // Go は固定版しか扱わないため pinned でもスキップしない
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        // Go の依存は常に pinned 扱い（VersionSpecKind::Exact）
        let dep = make_dependency("github.com/gin-gonic/gin", "1.9.0", Language::Go, true);

        // Go は always_pinned 言語なのでスキップしない
        assert!(judge.should_skip(&dep).is_none());
    }

    #[test]
    fn test_should_skip_java_pinned_dependency() {
        // Java/Gradle はレンジ指定を扱えるため、
        // `--include-pinned` なしでは pinned 依存をスキップする
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        // 固定バージョンの Java 依存
        let dep = make_dependency(
            "org.springframework:spring-core",
            "6.0.0",
            Language::Java,
            true,
        );

        // Java は always_pinned 言語ではないためスキップされる
        assert_eq!(judge.should_skip(&dep), Some(SkipReason::Pinned));
    }

    #[test]
    fn test_judge_go_pinned_without_include_pinned_flag() {
        // Go 依存は `--include-pinned` なしでも更新対象にする
        let filter = UpdateFilter::new(); // include_pinned は false
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("github.com/gin-gonic/gin", "1.9.0", Language::Go, true);
        let versions = vec![make_version_info("1.10.0", 10)];

        let result = judge.judge(&dep, &versions);
        // Go は always_pinned 言語なので更新される
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "1.10.0");
        }
    }

    #[test]
    fn test_judge_java_pinned_without_include_pinned_flag() {
        // Java/Gradle はレンジ指定を扱えるため、
        // `--include-pinned` なしでは pinned 依存をスキップする
        let filter = UpdateFilter::new(); // include_pinned は false
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency(
            "org.springframework:spring-core",
            "6.0.0",
            Language::Java,
            true,
        );
        let versions = vec![make_version_info("6.1.0", 10)];

        let result = judge.judge(&dep, &versions);
        // Java は always_pinned ではなく include_pinned も false なのでスキップされる
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::Pinned);
        }
    }

    #[test]
    fn test_judge_prevents_downgrade() {
        // 回帰テスト: 0.13 が 0.9.1 に「ダウングレード」されないことを確認する
        // 以前は文字列比較していたため semver 比較になっていなかった
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("mockall", "0.13.0", Language::Rust, false);
        let versions = vec![
            make_version_info("0.9.1", 100),
            make_version_info("0.10.0", 80),
            make_version_info("0.11.0", 60),
            make_version_info("0.12.0", 40),
            make_version_info("0.13.0", 20), // 現在のバージョン
        ];

        let result = judge.judge(&dep, &versions);
        // すでに最新なのでスキップされる
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::AlreadyLatest);
        }
    }

    #[test]
    fn test_judge_multi_digit_version_comparison() {
        // `1.10.0 > 1.9.0` を正しく semver 比較できることを確認する
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("serde", "1.9.0", Language::Rust, false);
        let versions = vec![
            make_version_info("1.8.0", 100),
            make_version_info("1.9.0", 80),
            make_version_info("1.10.0", 60),
            make_version_info("1.11.0", 40),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            // 1.9.0 のままでもダウングレードでもなく 1.11.0 に更新される
            assert_eq!(new_version, "1.11.0");
        }
    }

    #[test]
    fn test_judge_no_downgrade_when_current_is_newer() {
        // 現在版が公開済み候補より新しい場合はダウングレードせずスキップする
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("cocoa", "0.26.0", Language::Rust, false);
        let versions = vec![
            make_version_info("0.9.2", 200),
            make_version_info("0.20.0", 100),
            make_version_info("0.25.0", 50),
        ];

        let result = judge.judge(&dep, &versions);
        // 現在の 0.26.0 が候補の最新 0.25.0 より新しいのでスキップする
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::AlreadyLatest);
        }
    }

    #[test]
    fn test_judge_filters_prerelease_versions() {
        // 回帰テスト: stable 版から prerelease 版へは更新しない
        // 例: `react 19.2.1` は `19.3.0-canary-*` に更新しない
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("react", "19.2.1", Language::Node, false);
        let versions = vec![
            make_version_info("19.2.0", 30),
            make_version_info("19.2.1", 20),
            make_version_info("19.3.0-canary-52684925-20251110", 5), // prerelease なので無視する
        ];

        let result = judge.judge(&dep, &versions);
        // stable 版としてはすでに最新なのでスキップする
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::AlreadyLatest);
        }
    }

    #[test]
    fn test_judge_filters_various_prerelease_types() {
        // alpha, beta, rc, dev, canary がすべて除外されることを確認する
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("typescript", "5.9.0", Language::Node, false);
        let versions = vec![
            make_version_info("5.8.0", 100),
            make_version_info("5.9.0", 50),
            make_version_info("6.0.0-dev.20260103", 10), // dev なので無視する
            make_version_info("6.0.0-beta.1", 8),        // beta なので無視する
            make_version_info("6.0.0-alpha.5", 6),       // alpha なので無視する
        ];

        let result = judge.judge(&dep, &versions);
        // stable 版としては 5.9.0 が最新なのでスキップする
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::AlreadyLatest);
        }
    }

    #[test]
    fn test_judge_updates_to_stable_not_prerelease() {
        // stable と prerelease の両方がある場合は stable を選ぶ
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("vite", "7.0.0", Language::Node, false);
        let versions = vec![
            make_version_info("7.0.0", 50),
            make_version_info("7.1.0", 20), // stable なので選ばれる
            make_version_info("8.0.0-beta.5", 10), // prerelease なので無視する
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            // 8.0.0-beta.5 ではなく 7.1.0 に更新される
            assert_eq!(new_version, "7.1.0");
        }
    }

    #[test]
    fn test_judge_prerelease_current_allows_prerelease_update() {
        // 現在版が prerelease なら、より新しい prerelease への更新を許可する
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        // canary を使っている利用者は canary 更新も望んでいるとみなす
        let spec = VersionSpec::new(
            VersionSpecKind::Caret,
            "^19.3.0-canary-123",
            "19.3.0-canary-123",
        );
        let dep = Dependency::new("react", spec, false, Language::Node);

        let versions = vec![
            make_version_info("19.2.1", 30),
            make_version_info("19.3.0-canary-123", 20),
            make_version_info("19.3.0-canary-456", 10), // より新しい canary
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            // より新しい canary に更新される
            assert_eq!(new_version, "19.3.0-canary-456");
        }
    }

    #[test]
    fn test_judge_no_suitable_stable_version() {
        // 現在版が stable で、新しい候補が prerelease しかないなら更新対象なし
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("prettier", "3.7.0", Language::Node, false);
        let versions = vec![
            make_version_info("3.6.0", 50),
            make_version_info("3.7.0", 30),
            make_version_info("4.0.0-alpha.13", 10), // 新しい候補は alpha のみ
        ];

        let result = judge.judge(&dep, &versions);
        // stable 版としてはすでに最新なのでスキップする
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::AlreadyLatest);
        }
    }

    #[test]
    fn test_judge_python_pep440_rc_without_separator_not_chosen() {
        // 回帰テスト: PyPI が返すセパレータなし rc (例: 2.0.0rc1) を
        // 安定版ユーザーへ誤って更新候補として選ばない
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("urllib3", "1.9.0", Language::Python, false);
        let versions = vec![
            make_version_info("1.9.0", 100),
            make_version_info("2.0.0rc1", 10), // PEP 440 セパレータなし rc は prerelease
        ];

        let result = judge.judge(&dep, &versions);
        // 安定版候補は現状版だけなので更新されない (rc へ誤更新しない)
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::AlreadyLatest);
        }
    }

    #[test]
    fn test_judge_python_pep440_preview_spelling_not_chosen_for_stable_user() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("django", "1.0", Language::Python, false);
        let versions = vec![
            make_version_info("1.0", 100),
            make_version_info("2.0preview1", 10),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::AlreadyLatest);
        }
    }

    #[test]
    fn test_judge_python_pep440_prefers_stable_over_rc() {
        // 安定版と rc が両方ある場合は安定版を選ぶ
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("urllib3", "1.9.0", Language::Python, false);
        let versions = vec![
            make_version_info("1.9.0", 100),
            make_version_info("2.0.0rc1", 20), // prerelease なので無視する
            make_version_info("2.0.0", 10),    // 安定版なので選ばれる
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "2.0.0");
        }
    }

    #[test]
    fn test_extract_upper_bound() {
        // Range 制約から上限を抽出する補助関数の確認
        assert_eq!(
            extract_upper_bound(">=3.5.0,<4.0.0"),
            Some(("4.0.0".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound(">=1.0,<2.0"),
            Some(("2.0".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound(">=1.0, <2.0"),
            Some(("2.0".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound(">=1.0,<=2.0"),
            Some(("2.0".to_string(), true))
        );
        assert_eq!(
            extract_upper_bound("4.0.0...4.9.9"),
            Some(("4.9.9".to_string(), true))
        );
        assert_eq!(
            extract_upper_bound("4.0.0..<5.0.0"),
            Some(("5.0.0".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound("1.2.0 - 2.0.0"),
            Some(("2.0.0".to_string(), true))
        );
        assert_eq!(
            extract_upper_bound("[1.0,2.0)"),
            Some(("2.0".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound("(,2.0]"),
            Some(("2.0".to_string(), true))
        );
        assert_eq!(
            extract_upper_bound("]1.0,2.0["),
            Some(("2.0".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound("[1.0,2.0["),
            Some(("2.0".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound(">=1.0.0,<v2.0.0"),
            Some(("2.0.0".to_string(), false))
        );
        // 上限なし
        assert_eq!(extract_upper_bound(">=1.0"), None);
        // `>` のみで上限なし
        assert_eq!(extract_upper_bound(">1.0"), None);
    }

    /// 回帰テスト: ハイフンレンジの端点が x-range でも上限を抽出する。
    ///
    /// パーサ側が `1.2.x - 2.3.x` を Range として受理するのに上限抽出が数値
    /// セグメントしか読めず、上限フィルタが丸ごと効かなかった。judge が
    /// レジストリ最新版を選び、writer が下限だけを置換するため
    /// `4.17.x - 2.3.x` (= `>=4.17.0 <2.4.0-0`、空レンジ) を書き戻して
    /// `npm install` を壊していた。
    #[test]
    fn test_extract_upper_bound_hyphen_range_with_wildcard_endpoints() {
        // node-semver: `2.3.x` は `<2.4.0` 相当
        assert_eq!(
            extract_upper_bound("1.2.x - 2.3.x"),
            Some(("2.4".to_string(), false))
        );
        // `2.x` は `<3.0.0` 相当
        assert_eq!(
            extract_upper_bound("1.x - 2.x"),
            Some(("3".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound("1.X - 2.X"),
            Some(("3".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound("1.* - 2.*"),
            Some(("3".to_string(), false))
        );
        // 左端だけワイルドカード
        assert_eq!(
            extract_upper_bound("1.x - 2.0.0"),
            Some(("2.0.0".to_string(), true))
        );
        // v 接頭辞付き
        assert_eq!(
            extract_upper_bound("v1.x - v2.x"),
            Some(("3".to_string(), false))
        );
        // 右端だけワイルドカード (従来から動いていた形)
        assert_eq!(
            extract_upper_bound("1.0.0 - 2.3.x"),
            Some(("2.4".to_string(), false))
        );
    }

    /// 回帰テスト: `<=2.x` は node-semver では `<3.0.0`。
    ///
    /// 包含上限のまま `<=2` と読むと 2.0.1 以降の候補をすべて落とし、
    /// 有効な更新を無言で取りこぼす。排他側 (`<2.x` → `<2`) は `<2.0.0` と
    /// 等価なので従来どおりで正しい。
    #[test]
    fn test_extract_upper_bound_lte_with_wildcard() {
        assert_eq!(
            extract_upper_bound(">=1.0.0 <=2.x"),
            Some(("3".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound(">=1.0.0 <=2.3.x"),
            Some(("2.4".to_string(), false))
        );
        // ワイルドカードなしの `<=` は従来どおり包含上限
        assert_eq!(
            extract_upper_bound(">=1.0.0 <=2.3.4"),
            Some(("2.3.4".to_string(), true))
        );
        // 排他側は従来どおり
        assert_eq!(
            extract_upper_bound(">=1.0.0 <2.x"),
            Some(("2".to_string(), false))
        );
    }

    /// 回帰テスト: Cargo / npm の `<=` + 部分バージョンはその系列全体を含む。
    ///
    /// semver crate の `matches_exact` は comparator に patch が無ければ patch を
    /// 比較しないため `<=0.61` は `0.61.2` にマッチし、node-semver の `replaceXRange`
    /// も `<=2.0` を `<2.1.0` へ書き換える。包含上限のまま読むと `0.61.1` 以降が候補から
    /// 落ち、`0.61.0` を書き戻した後は毎回 AlreadyLatest になって永久に到達できなかった
    /// (実在例: `windows-sys = ">=0.59, <=0.61"` を書く terminal_size / winreg / colored)。
    #[test]
    fn test_extract_upper_bound_partial_lte_covers_series() {
        assert_eq!(
            super::extract_upper_bound(">=0.59, <=0.61", Language::Rust),
            Some(("0.62".to_string(), false))
        );
        assert_eq!(
            super::extract_upper_bound(">=1.0 <=2.0", Language::Node),
            Some(("2.1".to_string(), false))
        );
        // 1 セグメントの上限も系列全体 (`<=1` は 1.* 全部)
        assert_eq!(
            super::extract_upper_bound(">=0.9, <=1", Language::Rust),
            Some(("2".to_string(), false))
        );
        // 3 セグメントの完全指定は従来どおり包含上限
        assert_eq!(
            super::extract_upper_bound(">=1.0, <=2.0.0", Language::Rust),
            Some(("2.0.0".to_string(), true))
        );
        // PEP 440 / RubyGems / Composer は単純比較なので部分指定でも包含上限のまま
        assert_eq!(
            super::extract_upper_bound(">=1.0,<=2.0", Language::Python),
            Some(("2.0".to_string(), true))
        );
        assert_eq!(
            super::extract_upper_bound(">= 1.0, <= 2.0", Language::Ruby),
            Some(("2.0".to_string(), true))
        );
        assert_eq!(
            super::extract_upper_bound(">=1.0 <=2.0", Language::Php),
            Some(("2.0".to_string(), true))
        );
    }

    /// 回帰テスト: PEP 440 の epoch 付き上限を `<=` でも取りこぼさない。
    ///
    /// ワイルドカード対応でトークンを差し替えたとき epoch (`1!`) を落としており、
    /// `<=1!2.0` の上限が `1` に丸まって epoch 1 系の候補が全滅していた
    /// (`<` 側は `VERSION_TOKEN` のままだったので `<=` だけが壊れていた)。
    #[test]
    fn test_extract_upper_bound_lte_with_epoch() {
        assert_eq!(
            extract_upper_bound(">=1!1.0,<=1!2.0"),
            Some(("1!2.0".to_string(), true))
        );
        assert_eq!(
            extract_upper_bound(">=1!1.0,<1!2.0"),
            Some(("1!2.0".to_string(), false))
        );
    }

    #[test]
    fn test_extract_upper_bound_whitespace_handling() {
        // 回帰テスト: 前後の空白を除去して判定できることを確認する
        assert_eq!(
            extract_upper_bound("  >=1.0,<2.0  "),
            Some(("2.0".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound("  >=1.0,<=2.0  "),
            Some(("2.0".to_string(), true))
        );
        assert_eq!(
            extract_upper_bound(" 4.0.0..<5.0.0 "),
            Some(("5.0.0".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound(" 4.0.0...4.9.9 "),
            Some(("4.9.9".to_string(), true))
        );
        assert_eq!(
            extract_upper_bound("  1.2.0 - 2.0.0  "),
            Some(("2.0.0".to_string(), true))
        );
        assert_eq!(
            extract_upper_bound("  [1.0,2.0)  "),
            Some(("2.0".to_string(), false))
        );
    }

    #[test]
    fn test_extract_upper_bound_maven_inclusive_bracket() {
        // Maven 形式の閉区間: `[1.0,2.0]`
        assert_eq!(
            extract_upper_bound("[1.0,2.0]"),
            Some(("2.0".to_string(), true))
        );
        // Maven 形式の開区間: `(1.0,2.0)`
        assert_eq!(
            extract_upper_bound("(1.0,2.0)"),
            Some(("2.0".to_string(), false))
        );
        // Maven 形式で下限なし: `(,2.0)`
        assert_eq!(
            extract_upper_bound("(,2.0)"),
            Some(("2.0".to_string(), false))
        );
        // Maven 形式の単一指定: `[1.0]`
        assert_eq!(extract_upper_bound("[1.0]"), None);
        // Maven qualifier 付き上限: `[1.0,2.0.Final)`
        assert_eq!(
            extract_upper_bound("[1.0,2.0.Final)"),
            Some(("2.0.Final".to_string(), false))
        );
    }

    #[test]
    fn test_extract_upper_bound_v_prefix_normalization() {
        // 返却される上限値から `v` / `V` 接頭辞を除去する
        assert_eq!(
            extract_upper_bound(">=v1.0.0,<V2.0.0"),
            Some(("2.0.0".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound("v1.0.0...v2.0.0"),
            Some(("2.0.0".to_string(), true))
        );
        assert_eq!(
            extract_upper_bound("v1.0.0..<v3.0.0"),
            Some(("3.0.0".to_string(), false))
        );
    }

    #[test]
    fn test_extract_upper_bound_pep440_prefix_match() {
        // PEP 440 の prefix-match wildcard (`==1.2.*`) は `<1.3` 相当の排他的上限を持つ
        assert_eq!(
            extract_upper_bound("==1.2.*"),
            Some(("1.3".to_string(), false))
        );
        // `==1.*` は `<2` 相当
        assert_eq!(extract_upper_bound("==1.*"), Some(("2".to_string(), false)));
        // `==1.2.3.*` は `<1.2.4` 相当 (最後のリリースセグメントを +1)
        assert_eq!(
            extract_upper_bound("==1.2.3.*"),
            Some(("1.2.4".to_string(), false))
        );
        // 空白付き / `v` 接頭辞付きも許容する
        assert_eq!(
            extract_upper_bound("== 1.2.*"),
            Some(("1.3".to_string(), false))
        );
        // epoch 付き `1!2.3.*` は epoch を保持して上限を導出する
        assert_eq!(
            extract_upper_bound("==1!2.3.*"),
            Some(("1!2.4".to_string(), false))
        );
        // `!=1.2.*` は除外制約であり上限ではないため None
        assert_eq!(extract_upper_bound("!=1.2.*"), None);
        // 末尾が `.*` でない通常の `==1.2.3` は上限を持たない
        assert_eq!(extract_upper_bound("==1.2.3"), None);
    }

    #[test]
    fn test_judge_hyphen_range_respects_upper_bound() {
        // npm のハイフンレンジ `1.0.0 - 2.0.0` は `>=1.0.0 <=2.0.0` と同義
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("lodash", "1.0.0 - 2.0.0", "1.0.0", Language::Node);
        let versions = vec![
            make_version_info("1.0.0", 100),
            make_version_info("1.5.0", 50),
            make_version_info("2.0.0", 30), // ハイフンレンジは包含なので候補に入る
            make_version_info("2.1.0", 10), // 上限超過で除外
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "2.0.0");
        }
    }

    #[test]
    fn test_judge_hyphen_range_partial_upper_bound_allows_patch_updates() {
        // npm の `1.2.3 - 2.3` は `>=1.2.3 <2.4` と同義
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("lodash", "1.2.3 - 2.3", "1.2.3", Language::Node);
        let versions = vec![
            make_version_info("1.2.3", 100),
            make_version_info("2.3.5", 50), // `2.3.*` は上限内
            make_version_info("2.4.0", 10), // `2.4` は排他的上限なので除外
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "2.3.5");
        }
    }

    #[test]
    fn test_judge_composer_hyphen_range_partial_upper_bound_allows_patch_updates() {
        // Composer の `1.0 - 2.0` は `>=1.0.0 <2.1` と同義
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("vendor/package", "1.0 - 2.0", "1.0", Language::Php);
        let versions = vec![
            make_version_info("1.0.0", 100),
            make_version_info("2.0.9", 50), // `2.0.*` は上限内
            make_version_info("2.1.0", 10), // `2.1` は排他的上限なので除外
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "2.0.9");
        }
    }

    #[test]
    fn test_judge_pep440_prefix_match_respects_upper_bound() {
        // PEP 440 の `==1.2.*` は `>=1.2.0, <1.3.0` 相当。
        // 上限が効かないと judge が 2.5.0 を選び `==2.5.*` へ誤更新してしまうため、
        // 1.3 以上の候補が除外され major/minor を跨がないことを確認する。
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("requests", "==1.2.*", "1.2", Language::Python);
        let versions = vec![
            make_version_info("1.2.0", 100),
            make_version_info("1.2.5", 80), // `1.2.*` の範囲内 (書き換え後も `==1.2.*` なので phantom)
            make_version_info("1.3.0", 50), // 排他的上限 1.3 以上なので除外
            make_version_info("2.5.0", 10), // major 跨ぎ、除外されるべき
        ];

        let result = judge.judge(&dep, &versions);
        // `==1.2.*` の文字列は 1.2 系内では変化しないため AlreadyLatest (更新なし) になる。
        // 上限が無いと 2.5.0 への Update になってしまうので、ここは更新なしが正しい。
        assert!(!result.is_update());
    }

    #[test]
    fn test_judge_maven_range_exclusive() {
        // Maven レンジ `[1.0,2.0)` は `>=1.0 && <2.0`
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("org.example:lib", "[1.0,2.0)", "1.0", Language::Java);
        let versions = vec![
            make_version_info("1.0", 100),
            make_version_info("1.9", 50),
            make_version_info("2.0", 10), // 排他的上限なので除外
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "1.9");
        }
    }

    #[test]
    fn test_judge_maven_range_exclusive_alt_brackets() {
        // Maven の代替記法 `]1.0,2.0[` は下限排他なので安全に書き換えられない
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("org.example:lib", "]1.0,2.0[", "1.0", Language::Java);
        let versions = vec![
            make_version_info("1.0", 100),
            make_version_info("1.9", 50),
            make_version_info("2.0", 10), // 排他的上限なので除外
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(
                reason,
                SkipReason::ParseError("constraint cannot be updated safely".to_string())
            );
        }
    }

    #[test]
    fn test_judge_maven_range_with_qualifier_upper_bound() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep =
            make_range_dependency("org.example:lib", "[1.0,2.0.Final)", "1.0", Language::Java);
        let versions = vec![
            make_version_info("1.0", 100),
            make_version_info("1.9", 50),
            make_version_info("2.1", 10), // 上限より大きいので除外されるべき
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "1.9");
        }
    }

    #[test]
    fn test_judge_maven_range_inclusive() {
        // Maven レンジ `[1.0,2.0]` は `>=1.0 && <=2.0`
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("org.example:lib", "[1.0,2.0]", "1.0", Language::Java);
        let versions = vec![
            make_version_info("1.0", 100),
            make_version_info("1.9", 50),
            make_version_info("2.0", 30), // 包含上限なので候補に入る
            make_version_info("2.1", 10), // 上限超過で除外
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "2.0");
        }
    }

    #[test]
    fn test_judge_swift_half_open_range_respects_upper_bound() {
        // Swift の半開レンジ `4.0.0..<5.0.0` は `>=4.0.0 && <5.0.0`
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("vapor/vapor", "4.0.0..<5.0.0", "4.0.0", Language::Swift);
        let versions = vec![
            make_version_info("4.0.0", 100),
            make_version_info("4.99.0", 50),
            make_version_info("5.0.0", 10), // 半開レンジの上限なので除外
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "4.99.0");
        }
    }

    fn make_range_dependency(
        name: &str,
        raw: &str,
        version: &str,
        language: Language,
    ) -> Dependency {
        let spec = VersionSpec::new(VersionSpecKind::Range, raw, version);
        Dependency::new(name, spec, false, language)
    }

    /// Issue #94: 排他的な上限 `<V` と同じ版のプレリリースを、上限の内側とみなさない
    /// (PEP 440・Composer・node-semver・Cargo)。現在版がプレリリースでも、上の系列の
    /// プレリリースへ移って範囲外 (npm / Cargo) や充足できない (Python / Composer) 制約を書かない。
    #[test]
    fn test_judge_exclusive_upper_bound_excludes_its_own_prereleases() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        for (language, raw, current, versions) in [
            (
                Language::Python,
                ">=2.0.0rc1,<3",
                "2.0.0rc1",
                ["2.0.0rc1", "2.0.0", "2.1.0", "3.0.0rc1", "3.0.0"],
            ),
            (
                Language::Node,
                ">=2.0.0-rc.1 <3.0.0",
                "2.0.0-rc.1",
                ["2.0.0-rc.1", "2.0.0", "2.1.0", "3.0.0-rc.1", "3.0.0"],
            ),
            (
                Language::Rust,
                ">=2.0.0-rc.1, <3.0.0",
                "2.0.0-rc.1",
                ["2.0.0-rc.1", "2.0.0", "2.1.0", "3.0.0-rc.1", "3.0.0"],
            ),
            (
                Language::Php,
                ">=2.0.0-RC1 <3.0",
                "2.0.0-RC1",
                ["2.0.0-RC1", "2.0.0", "2.1.0", "3.0.0-RC2", "3.0.0"],
            ),
        ] {
            let dep = make_range_dependency("example", raw, current, language);
            let versions: Vec<_> = versions
                .iter()
                .zip([50, 40, 30, 20, 10])
                .map(|(version, days_ago)| make_version_info(version, days_ago))
                .collect();
            match judge.judge(&dep, &versions) {
                UpdateResult::Update { new_version, .. } => {
                    assert_eq!(new_version, "2.1.0", "{language:?} {raw}")
                }
                other => panic!("{language:?} {raw}: {other:?}"),
            }
        }
        // 上限そのものがプレリリースなら、それより前の同じ版のプレリリースは範囲内
        let dep = make_range_dependency(
            "example",
            ">=2.0.0-rc.1 <3.0.0-rc.2",
            "2.0.0-rc.1",
            Language::Node,
        );
        let versions = vec![
            make_version_info("2.0.0-rc.1", 50),
            make_version_info("2.1.0", 40),
            make_version_info("3.0.0-rc.1", 30),
            make_version_info("3.0.0-rc.2", 20),
        ];
        // 安定版があればそれを選び、安定版が無い場合に上限直前の RC を選ぶ。
        assert!(
            matches!(judge.judge(&dep, &versions), UpdateResult::Update { new_version, .. } if new_version == "2.1.0")
        );
        match judge.judge(&dep, &versions[2..]) {
            UpdateResult::Update { new_version, .. } => assert_eq!(new_version, "3.0.0-rc.1"),
            other => panic!("{other:?}"),
        }
    }

    /// Issue #157: Rust の更新先に build metadata が付いていても (`1.2.1+spec-1.1.0`)、書き込みと
    /// 同じく落とした表記で整形する。以前は `~1` を `~1.2.1+spec-1.1.0` と整形して、書いても
    /// 変わらない (`~1` のまま) 更新を毎回報告していた。
    #[test]
    fn test_judge_formats_rust_updates_without_build_metadata() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let versions = vec![
            make_version_info("1.1.8+spec-1.1.0", 60),
            make_version_info("1.2.1+spec-1.1.0", 30),
        ];
        let parse = |raw: &str| {
            Dependency::new(
                "toml",
                crate::parser::get_parser(Language::Rust)
                    .parse(raw)
                    .unwrap(),
                false,
                Language::Rust,
            )
        };
        // `~1` は 1.x の範囲で、1.2.1 も範囲内なので書き換えない
        assert!(matches!(
            judge.judge(&parse("~1"), &versions),
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                ..
            }
        ));
        // 通常の更新は従来どおり。更新先の版はレジストリの表記 (build metadata 付き) のまま
        assert!(matches!(
            judge.judge(&parse("1.1.8"), &versions),
            UpdateResult::Update { new_version, .. } if new_version == "1.2.1+spec-1.1.0"
        ));
    }

    /// Issue #156: Java の安定版の利用者を、Maven の beta の省略形 (`-b<数字>`) へ更新しない
    #[test]
    fn test_judge_java_keeps_stable_users_off_maven_beta_shorthands() {
        let judge = UpdateJudge::new(UpdateFilter::new().with_include_pinned(true));
        let dep = make_dependency("javax.xml.bind:jaxb-api", "2.3.1", Language::Java, false);
        let versions = vec![
            make_version_info("2.3.0", 60),
            make_version_info("2.3.1", 50),
            make_version_info("2.4.0-b180725.0427", 40),
            make_version_info("2.4.0-b180830.0359", 30),
        ];
        assert!(
            matches!(
                judge.judge(&dep, &versions),
                UpdateResult::Skip {
                    reason: SkipReason::AlreadyLatest,
                    ..
                }
            ),
            "{:?}",
            judge.judge(&dep, &versions)
        );
        // beta の利用者には、新しい beta を候補に残す
        let beta = make_dependency(
            "javax.xml.bind:jaxb-api",
            "2.4.0-b180725.0427",
            Language::Java,
            false,
        );
        assert!(matches!(
            judge.judge(&beta, &versions),
            UpdateResult::Update { new_version, .. } if new_version == "2.4.0-b180830.0359"
        ));
    }

    /// Issue #155: 上限と同じ版のプレリリースかどうかは、言語ごとの規則で判定する。
    /// 共通の判定は Composer の区切りのない `5.0.0beta1` や semver の `3.0.0-0` / `-pr.1` を
    /// 見抜けず、`>=5.0.0beta1 <5.0` のような充足できない制約を書いていた。
    #[test]
    fn test_judge_exclusive_upper_bound_uses_the_ecosystem_prerelease_rules() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        for (language, raw, current, versions, expected) in [
            (
                Language::Php,
                ">=4.0.0-beta1 <5.0",
                "4.0.0-beta1",
                [
                    "4.0.0-beta1",
                    "4.0.0",
                    "4.19.5",
                    "5.0.0alpha3",
                    "5.0.0beta1",
                ],
                "4.19.5",
            ),
            (
                Language::Node,
                ">=2.0.0-rc.1 <3.0.0",
                "2.0.0-rc.1",
                ["2.0.0-rc.1", "2.0.0", "2.1.0", "3.0.0-0", "3.0.0-pr.1"],
                "2.1.0",
            ),
            (
                Language::Rust,
                ">=2.0.0-rc.1, <3.0.0",
                "2.0.0-rc.1",
                ["2.0.0-rc.1", "2.0.0", "2.1.0", "3.0.0-0", "3.0.0-pr.1"],
                "2.1.0",
            ),
        ] {
            let dep = make_range_dependency("example", raw, current, language);
            let versions: Vec<_> = versions
                .iter()
                .zip([50, 40, 30, 20, 10])
                .map(|(version, days_ago)| make_version_info(version, days_ago))
                .collect();
            match judge.judge(&dep, &versions) {
                UpdateResult::Update { new_version, .. } => {
                    assert_eq!(new_version, expected, "{language:?} {raw}")
                }
                other => panic!("{language:?} {raw}: {other:?}"),
            }
        }
    }

    #[test]
    fn test_judge_range_respects_upper_bound() {
        // 回帰テスト: `paramiko>=3.5.0,<4.0.0` は 4.0.0 に更新されない
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("paramiko", ">=3.5.0,<4.0.0", "3.5.0", Language::Python);
        let versions = vec![
            make_version_info("3.5.0", 100),
            make_version_info("3.6.0", 50),
            make_version_info("3.9.0", 20),
            make_version_info("4.0.0", 10), // 上限制約により除外される
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            // 4.0.0 ではなく 3.9.0 に更新される
            assert_eq!(new_version, "3.9.0");
        }
    }

    #[test]
    fn test_judge_gradle_strict_range_prefer_respects_upper_bound() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency(
            "org.slf4j:slf4j-api",
            "[1.7, 1.8[!!1.7.25",
            "1.7.25",
            Language::Java,
        );
        let versions = vec![
            make_version_info("1.7.36", 50),
            make_version_info("1.8.0", 20),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "1.7.36");
        }
    }

    #[test]
    fn test_judge_rejected_versions_are_excluded() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);
        let spec = VersionSpec::new(VersionSpecKind::Range, "[1.0,2.0[", "1.5")
            .with_rejected_versions(["1.7"]);
        let dep = Dependency::new("org.example:demo", spec, false, Language::Java);
        let versions = vec![make_version_info("1.6", 50), make_version_info("1.7", 20)];

        let result = judge.judge(&dep, &versions);
        match result {
            UpdateResult::Update { new_version, .. } => {
                assert_eq!(new_version, "1.6");
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn test_judge_rejected_dynamic_versions_are_excluded() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);
        let spec = VersionSpec::new(VersionSpecKind::Range, "[1.0,3.0[", "1.5")
            .with_rejected_versions(["2.+"]);
        let dep = Dependency::new("org.example:demo", spec, false, Language::Java);
        let versions = vec![make_version_info("1.9", 50), make_version_info("2.1", 20)];

        let result = judge.judge(&dep, &versions);
        match result {
            UpdateResult::Update { new_version, .. } => {
                assert_eq!(new_version, "1.9");
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn test_judge_rejected_version_range_is_excluded() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let spec = VersionSpec::new(VersionSpecKind::Range, "[1.0,2.0)", "1.4")
            .with_rejected_versions(["[1.5,1.9)"]);
        let dep = Dependency::new("org.example:demo", spec, false, Language::Java);
        let versions = vec![
            make_version_info("1.5", 50),
            make_version_info("1.8", 30),
            make_version_info("1.9", 20),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(matches!(
            result,
            UpdateResult::Update { ref new_version, .. } if new_version == "1.9"
        ));
        assert!(matches_rejected_version(&dep, "1.5", "[1.5,1.9)"));
        assert!(matches_rejected_version(&dep, "1.8", "[1.5,1.9)"));
        assert!(!matches_rejected_version(&dep, "1.9", "[1.5,1.9)"));
    }

    #[test]
    fn test_judge_range_upper_bound_first_updates_lower_bound() {
        // 上限制約が先に書かれていても、更新するのは下限側だけ
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("paramiko", "<4.0.0,>=3.5.0", "3.5.0", Language::Python);
        let versions = vec![
            make_version_info("3.5.0", 100),
            make_version_info("3.9.0", 20),
            make_version_info("4.0.0", 10), // 上限制約により除外される
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "3.9.0");
        }
    }

    #[test]
    fn test_judge_range_exclusive_lower_bound_skips_with_parse_error() {
        // `>最新候補` に書き換えると最新候補自身が制約を満たさない
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("package", ">1.0,<2.0", "1.0", Language::Python);
        let versions = vec![make_version_info("1.9", 20), make_version_info("2.0", 10)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(
                reason,
                SkipReason::ParseError("constraint cannot be updated safely".to_string())
            );
        }
    }

    /// 回帰テスト (#174): `django~=5.0rc1` は `constraint cannot be updated safely` で止めず、
    /// 5.* の最新へ `~=5.2` と書き換える
    #[test]
    fn test_judge_python_compatible_release_with_prerelease_lower_bound_updates() {
        use crate::parser::{PythonVersionParser, VersionParser};

        let judge = UpdateJudge::new(UpdateFilter::new());
        let spec = PythonVersionParser.parse("~=5.0rc1").unwrap();
        let dep = Dependency::new("django", spec, false, Language::Python);
        let versions = vec![
            make_version_info("5.0rc1", 40),
            make_version_info("5.0", 30),
            make_version_info("5.2", 20),
            make_version_info("6.0", 10),
        ];
        match judge.judge(&dep, &versions) {
            UpdateResult::Update { new_version, .. } => assert_eq!(new_version, "5.2"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            dep.version_spec.try_format_updated("5.2").as_deref(),
            Some("~=5.2")
        );
    }

    #[test]
    fn test_judge_strict_greater_skips_with_parse_error() {
        // 単独の `>` は最新候補へ更新すると `>最新候補` になり、解決不能になり得る
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let spec = VersionSpec::new(VersionSpecKind::Greater, ">1.0", "1.0").with_prefix(">");
        let dep = Dependency::new("package", spec, false, Language::Python);
        let versions = vec![make_version_info("2.0", 20)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(
                reason,
                SkipReason::ParseError("constraint cannot be updated safely".to_string())
            );
        }
    }

    #[test]
    fn test_judge_upper_bound_only_skips_with_parse_error() {
        // 単独の `<` / `<=` は上限だけの制約なので、自動更新で上限を広げない
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let spec = VersionSpec::new(VersionSpecKind::LessOrEqual, "<=2.0", "2.0").with_prefix("<=");
        let dep = Dependency::new("package", spec, false, Language::Python);
        let versions = vec![make_version_info("3.0", 20)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(
                reason,
                SkipReason::ParseError("constraint cannot be updated safely".to_string())
            );
        }
    }

    #[test]
    fn test_judge_range_already_at_max_within_bound() {
        // 上限内で既に最新ならスキップする
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("paramiko", ">=3.5.0,<4.0.0", "3.9.0", Language::Python);
        let versions = vec![
            make_version_info("3.5.0", 100),
            make_version_info("3.9.0", 20), // 現在のバージョン
            make_version_info("4.0.0", 10), // 上限制約により除外
            make_version_info("4.1.0", 5),  // 上限制約により除外
        ];

        let result = judge.judge(&dep, &versions);
        // 上限内では 3.9.0 が最新なのでスキップする
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::AlreadyLatest);
        }
    }

    #[test]
    fn test_judge_range_respects_inclusive_upper_bound() {
        // 包含上限なら境界値そのものを許可する
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("package", ">=1.0,<=2.0", "1.0", Language::Python);
        let versions = vec![
            make_version_info("1.0", 100),
            make_version_info("2.0", 50), // 上限内なので候補に入る
            make_version_info("2.1", 20), // 上限超過で除外
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "2.0");
        }
    }

    #[test]
    fn test_judge_swift_closed_range_respects_upper_bound() {
        // Swift の閉レンジ (`...`) は包含上限を持つ
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("vapor/vapor", "4.0.0...4.9.9", "4.0.0", Language::Swift);
        let versions = vec![
            make_version_info("4.0.0", 100),
            make_version_info("4.9.9", 50), // 上限内なので候補に入る
            make_version_info("5.0.0", 20), // 上限超過で除外
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "4.9.9");
        }
    }

    #[test]
    fn test_judge_range_no_suitable_version_all_above_bound() {
        // 新しい候補がすべて上限超過なら更新候補は存在しない
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("package", ">=1.0,<2.0", "1.0", Language::Python);
        let versions = vec![
            make_version_info("1.0", 100), // 現在のバージョン
            make_version_info("2.0", 50),  // 上限超過で除外
            make_version_info("3.0", 20),  // 上限超過で除外
        ];

        let result = judge.judge(&dep, &versions);
        // 上限内に現在版より新しい候補がないのでスキップする
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::AlreadyLatest);
        }
    }

    #[test]
    fn test_judge_range_without_upper_bound_updates_normally() {
        // 上限なし Range（`>=` のみ）は最新へ更新される
        // パーサ上は本来この分類で来ないが、防御的な挙動を確認する
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        // 上限なし Range を直接作る境界ケース
        let spec = VersionSpec::new(VersionSpecKind::Range, ">=1.0", "1.0");
        let dep = Dependency::new("package", spec, false, Language::Python);

        let versions = vec![
            make_version_info("1.0", 100),
            make_version_info("2.0", 50),
            make_version_info("3.0", 20),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            // 上限がないので最新へ更新される
            assert_eq!(new_version, "3.0");
        }
    }

    #[test]
    fn test_judge_pep440_compatible_release_respects_upper_bound() {
        // PEP 440 の `~=1.2.3` は `>=1.2.3, <1.3.0` 相当。1.3.0 以上は除外される
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);
        let dep = make_range_dependency("requests", "~=1.2.3", "1.2.3", Language::Python);
        let versions = vec![
            make_version_info("1.2.3", 100),
            make_version_info("1.2.9", 80), // 上限内の最新
            make_version_info("1.3.0", 50), // 排他的上限なので除外
            make_version_info("2.0.0", 10), // major 跨ぎで除外
        ];
        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "1.2.9");
        }
    }

    #[test]
    fn test_judge_pep440_compatible_release_two_part_respects_upper_bound() {
        // PEP 440 の `~=1.2` は `>=1.2, <2.0` 相当。2.0 以上は除外される
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);
        let dep = make_range_dependency("requests", "~=1.2", "1.2", Language::Python);
        let versions = vec![
            make_version_info("1.2", 100),
            make_version_info("1.9", 50), // 上限内の最新
            make_version_info("2.0", 10), // 排他的上限なので除外
        ];
        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "1.9");
        }
    }

    #[test]
    fn test_judge_mixed_lower_bounds_without_upper_skips_safely() {
        // `>=1.2.3, ^1.3` のように上限 (`<`) のない複数下限の混在は、
        // 下限だけ進めると充足不能になり得るため安全に書き換えられず Skip する
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);
        let dep = make_range_dependency("some_crate", ">=1.2.3, ^1.3", "1.3", Language::Rust);
        let versions = vec![
            make_version_info("1.3.0", 50),
            make_version_info("1.5.0", 20),
        ];
        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(
                reason,
                SkipReason::ParseError("constraint cannot be updated safely".to_string())
            );
        }
    }

    #[test]
    fn test_judge_unsupported_range_skips_with_parse_error() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("vendor/package", "^1 || ^2", "1", Language::Node);
        let versions = vec![
            make_version_info("1.0.0", 100),
            make_version_info("2.5.0", 20),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(
                reason,
                SkipReason::ParseError("constraint cannot be updated safely".to_string())
            );
        }
    }

    #[test]
    fn test_judge_short_version_equivalent_to_full() {
        // 回帰テスト: `"0.15"` は `"0.15.0"` と同値として扱う
        // そのため現在版が `0.15` で最新候補が `0.15.0` なら `AlreadyLatest` になる
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        // `vte = "0.15"` で最新候補が `0.15.0` のケースを再現する
        let dep = make_dependency("vte", "0.15", Language::Rust, false);
        let versions = vec![
            make_version_info("0.14.0", 100),
            make_version_info("0.15.0", 50), // latest だが current の `0.15` と同値
        ];

        let result = judge.judge(&dep, &versions);
        // `0.15 == 0.15.0` なのでスキップする
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::AlreadyLatest);
        }
    }

    #[test]
    fn test_extract_upper_bound_maven_exclusive() {
        // Maven 半開区間の上限抽出
        let result = extract_upper_bound("[1.0,2.0)");
        assert_eq!(result, Some(("2.0".to_string(), false)));
    }

    #[test]
    fn test_extract_upper_bound_maven_inclusive() {
        // Maven 閉区間の上限抽出
        let result = extract_upper_bound("[1.0,2.0]");
        assert_eq!(result, Some(("2.0".to_string(), true)));
    }

    #[test]
    fn test_extract_upper_bound_maven_alt_brackets() {
        // Maven 代替記法 `]1.0,2.0[` は両端排他
        let result = extract_upper_bound("]1.0,2.0[");
        assert_eq!(result, Some(("2.0".to_string(), false)));
    }

    #[test]
    fn test_extract_upper_bound_swift_half_open() {
        // Swift 半開レンジ（引用符なしの内部表現）
        let result = extract_upper_bound("1.0.0..<2.0.0");
        assert_eq!(result, Some(("2.0.0".to_string(), false)));
    }

    #[test]
    fn test_extract_upper_bound_swift_closed() {
        // Swift 閉レンジ（引用符なしの内部表現）
        let result = extract_upper_bound("1.0.0...2.0.0");
        assert_eq!(result, Some(("2.0.0".to_string(), true)));
    }

    #[test]
    fn test_extract_upper_bound_hyphen_range() {
        let result = extract_upper_bound("1.0.0 - 2.0.0");
        assert_eq!(result, Some(("2.0.0".to_string(), true)));
    }

    #[test]
    fn test_extract_upper_bound_hyphen_range_partial_upper() {
        let result = extract_upper_bound("1.2.3 - 2.3");
        assert_eq!(result, Some(("2.4".to_string(), false)));
    }

    #[test]
    fn test_extract_upper_bound_hyphen_range_single_segment_upper() {
        let result = extract_upper_bound("1 - 2");
        assert_eq!(result, Some(("3".to_string(), false)));
    }

    #[test]
    fn test_extract_upper_bound_lte() {
        let result = extract_upper_bound(">=1.0.0 <=2.0.0");
        assert_eq!(result, Some(("2.0.0".to_string(), true)));
    }

    #[test]
    fn test_extract_upper_bound_lt() {
        let result = extract_upper_bound(">=1.0.0 <2.0.0");
        assert_eq!(result, Some(("2.0.0".to_string(), false)));
    }

    #[test]
    fn test_extract_upper_bound_v_prefix() {
        // v接頭辞は除去される
        let result = extract_upper_bound(">=v1.0.0 <v2.0.0");
        assert_eq!(result, Some(("2.0.0".to_string(), false)));
    }

    #[test]
    fn test_extract_upper_bound_maven_qualifier() {
        // Maven qualifier 付き上限
        let result = extract_upper_bound("[1.0,2.0.Final)");
        assert_eq!(result, Some(("2.0.Final".to_string(), false)));
    }

    #[test]
    fn test_extract_upper_bound_maven_multi_part_qualifier() {
        // 複数区切りの qualifier 付き上限
        let result = extract_upper_bound("[1.0,2.0-beta1-SNAPSHOT)");
        assert_eq!(result, Some(("2.0-beta1-SNAPSHOT".to_string(), false)));
    }

    #[test]
    fn test_extract_upper_bound_no_upper() {
        // 上限なし
        let result = extract_upper_bound(">=1.0.0");
        assert_eq!(result, None);
    }

    #[test]
    fn test_should_skip_go_pinned_without_include_pinned() {
        // `// pinned` 付き GoPinned は `include_pinned` なしならスキップされる
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let spec = VersionSpec::new(VersionSpecKind::GoPinned, "v1.0.0", "1.0.0");
        let dep = Dependency::new("github.com/critical/lib", spec, false, Language::Go);

        assert_eq!(judge.should_skip(&dep), Some(SkipReason::Pinned));
    }

    #[test]
    fn test_should_skip_go_pinned_with_include_pinned() {
        // GoPinned でも `--include-pinned` を付ければ更新対象になる
        let filter = UpdateFilter::new().with_include_pinned(true);
        let judge = UpdateJudge::new(filter);

        let spec = VersionSpec::new(VersionSpecKind::GoPinned, "v1.0.0", "1.0.0");
        let dep = Dependency::new("github.com/critical/lib", spec, false, Language::Go);

        assert!(judge.should_skip(&dep).is_none());
    }

    #[test]
    fn test_judge_go_pinned_skips_update() {
        // GoPinned 依存は `judge` でもスキップされる
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let spec = VersionSpec::new(VersionSpecKind::GoPinned, "v1.0.0", "1.0.0");
        let dep = Dependency::new("github.com/critical/lib", spec, false, Language::Go);
        let versions = vec![make_version_info("2.0.0", 10)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::Pinned);
        }
    }

    #[test]
    fn test_judge_go_pinned_with_include_pinned_updates() {
        // GoPinned でも `--include-pinned` なら更新される
        let filter = UpdateFilter::new().with_include_pinned(true);
        let judge = UpdateJudge::new(filter);

        let spec = VersionSpec::new(VersionSpecKind::GoPinned, "v1.0.0", "1.0.0");
        let dep = Dependency::new("github.com/critical/lib", spec, false, Language::Go);
        let versions = vec![make_version_info("2.0.0", 10)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "2.0.0");
        }
    }

    #[test]
    fn test_judge_go_excluded_version_is_not_selected() {
        let filter = UpdateFilter::new().with_include_pinned(true);
        let judge = UpdateJudge::new(filter);

        let spec = VersionSpec::new(VersionSpecKind::GoPinned, "v1.9.1", "1.9.1")
            .with_rejected_versions(["v1.10.0"]);
        let dep = Dependency::new("example.com/module", spec, false, Language::Go);
        let versions = vec![
            make_version_info("1.9.2", 20),
            make_version_info("1.10.0", 10),
        ];

        let result = judge.judge(&dep, &versions);
        match result {
            UpdateResult::Update { new_version, .. } => {
                assert_eq!(new_version, "1.9.2");
            }
            other => panic!("予期しない更新判定: {other:?}"),
        }
    }

    #[test]
    fn test_extract_upper_bound_maven_alt_inclusive() {
        // Maven 代替記法 `]1.0,2.0]` は下限排他・上限包含
        let result = extract_upper_bound("]1.0,2.0]");
        assert_eq!(result, Some(("2.0".to_string(), true)));
    }

    #[test]
    fn test_judge_short_version_can_still_update() {
        // 短縮バージョン指定でも、より新しい候補があれば更新される
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        // `tokio = "1"` で最新候補が `1.49.0` のケースを再現する
        let dep = make_dependency("tokio", "1", Language::Rust, false);
        let versions = vec![
            make_version_info("1.0.0", 200),
            make_version_info("1.48.0", 50),
            make_version_info("1.49.0", 20),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "1.49.0");
        }
    }

    #[test]
    fn test_extract_upper_bound_maven_lower_open_exclusive() {
        // Maven 下限なし排他的上限 `(,2.0)` は上限 2.0 で排他
        let result = extract_upper_bound("(,2.0)");
        assert_eq!(result, Some(("2.0".to_string(), false)));
    }

    #[test]
    fn test_extract_upper_bound_maven_lower_open_inclusive() {
        // Maven 下限なし包含上限 `(,2.0]` は上限 2.0 で包含
        let result = extract_upper_bound("(,2.0]");
        assert_eq!(result, Some(("2.0".to_string(), true)));
    }

    #[test]
    fn test_extract_upper_bound_maven_upper_open() {
        // Maven 上限なし `[1.0,)` は上限なし → None
        let result = extract_upper_bound("[1.0,)");
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_upper_bound_maven_single_exact() {
        // Maven 単一指定 `[1.5]` はカンマなしなので正規表現にマッチしない → None
        let result = extract_upper_bound("[1.5]");
        assert_eq!(result, None);
    }

    #[test]
    fn test_judge_maven_lower_open_range() {
        // Maven 下限なし `(,2.0]` はフォーマット更新不可で ParseError スキップになる
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let dep = make_range_dependency("org.example:lib", "(,2.0]", "0.0", Language::Java);
        let versions = vec![make_version_info("1.0", 100), make_version_info("1.9", 50)];

        let result = judge.judge(&dep, &versions);
        // 下限なし Maven 形式は安全に書き換えられないため ParseError でスキップ
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(
                reason,
                SkipReason::ParseError("constraint cannot be updated safely".to_string())
            );
        }
    }

    /// 回帰テスト: `<=` regex が先に勝って緩い上限を返さない。
    /// `>=1,<2,<=3` では最も厳しい `<2` (排他) を採用する。
    #[test]
    fn test_extract_upper_bound_multiple_bounds_picks_strictest() {
        assert_eq!(
            extract_upper_bound(">=1,<2,<=3"),
            Some(("2".to_string(), false))
        );
        // 順序を入れ替えても同じ結果になる
        assert_eq!(
            extract_upper_bound(">=1,<=3,<2"),
            Some(("2".to_string(), false))
        );
        // 同値の上限が `<` と `<=` で並ぶ場合は排他的 (`<`) を優先する
        assert_eq!(
            extract_upper_bound(">=1,<2,<=2"),
            Some(("2".to_string(), false))
        );
        // `<=` のみ複数なら最小の包含上限
        assert_eq!(
            extract_upper_bound(">=1,<=3,<=2.5"),
            Some(("2.5".to_string(), true))
        );
    }

    /// 回帰テスト: Maven の qualifier 付き下限 `[1.0-2,2.0)` がハイフンレンジに
    /// 誤マッチして誤った上限 (充足不能レンジ) を返さない。
    /// Maven 形式 (完全アンカー付き) を最初に評価する。
    #[test]
    fn test_extract_upper_bound_maven_qualifier_lower_bound_not_hyphen_range() {
        assert_eq!(
            extract_upper_bound("[1.0-2,2.0)"),
            Some(("2.0".to_string(), false))
        );
        assert_eq!(
            extract_upper_bound("[1.0-rc1,2.0]"),
            Some(("2.0".to_string(), true))
        );
    }

    /// 回帰テスト: ハイフンレンジは npm/Composer 仕様どおりスペース必須。
    /// スペースなしハイフン (`1.0-2`) はハイフンレンジとして解釈しない。
    #[test]
    fn test_extract_upper_bound_hyphen_requires_spaces() {
        // スペースなしハイフンは prerelease/qualifier 付きバージョンであり、
        // 上限制約を持たない
        assert_eq!(extract_upper_bound("1.0-2"), None);
        assert_eq!(extract_upper_bound(">=1.0-beta"), None);
        // スペース付きは従来どおりハイフンレンジ
        assert_eq!(
            extract_upper_bound("1.0 - 2.0"),
            Some(("2.1".to_string(), false))
        );
    }

    /// 回帰テスト (phantom update): 書き換え結果が raw と同値になる場合は
    /// 「更新あり」と報告し続けず AlreadyLatest として扱う。
    /// 例: Wildcard `1.x` の範囲内に最新版 (1.9.3) がある場合、writer は no-op。
    #[test]
    fn test_judge_wildcard_phantom_update_reports_already_latest() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        // node パーサ同様、Wildcard spec の version には先頭の数値部分が入る
        let spec = VersionSpec::new(VersionSpecKind::Wildcard, "1.x", "1");
        let dep = Dependency::new("lodash", spec, false, Language::Node);
        let versions = vec![
            make_version_info("1.0.0", 100),
            make_version_info("1.9.3", 10), // `1.x` 範囲内の最新 → 書き換え不要
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip {
            reason,
            released_at,
            ..
        } = result
        {
            assert_eq!(reason, SkipReason::AlreadyLatest);
            // ワイルドカードは具体的なリリースを特定しない
            assert_eq!(released_at, None);
        }
    }

    #[test]
    fn test_judge_wildcard_updates_when_shape_changes() {
        // `1.x` → `2.x` のように文字列が変わる場合は通常どおり更新される
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let spec = VersionSpec::new(VersionSpecKind::Wildcard, "1.x", "1");
        let dep = Dependency::new("lodash", spec, false, Language::Node);
        let versions = vec![
            make_version_info("1.9.3", 50),
            make_version_info("2.4.1", 10), // `2.x` へ形が変わる
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "2.4.1");
        }
    }

    /// 回帰テスト: 「現在版より新しい候補がそもそも無い」場合は
    /// `--max-change` 指定があっても ChangeLevelLimited ではなく AlreadyLatest。
    #[test]
    fn test_judge_max_change_all_older_candidates_already_latest() {
        use crate::domain::ChangeLevel;
        let filter = UpdateFilter::new().with_max_change(ChangeLevel::Patch);
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "2.0.0", Language::Node, false);
        // 候補は全部古い。major 差のため max_change=patch で allowed は空になるが、
        // 新しい候補が無いだけなので AlreadyLatest が正しい
        let versions = vec![make_version_info("1.0.0", 100)];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip {
            reason,
            released_at,
            ..
        } = result
        {
            assert_eq!(reason, SkipReason::AlreadyLatest);
            assert_eq!(released_at, None);
        }
    }

    #[test]
    fn test_judge_max_change_newer_excluded_reports_change_level_limited() {
        use crate::domain::ChangeLevel;
        // 新しい候補が max_change で除外された場合は従来どおり ChangeLevelLimited
        let filter = UpdateFilter::new().with_max_change(ChangeLevel::Patch);
        let judge = UpdateJudge::new(filter);

        let dep = make_dependency("lodash", "2.0.0", Language::Node, false);
        let versions = vec![make_version_info("3.0.0", 10)]; // major 差で除外

        let result = judge.judge(&dep, &versions);
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::ChangeLevelLimited(ChangeLevel::Patch));
        }
    }

    /// 回帰テスト (Python rc 利用者の安定版昇格): 現在版が `2.0.0rc1` のとき、
    /// 安定版 2.0.0 への更新が AlreadyLatest にならず Update と判定される。
    /// parser/python.rs が prerelease 部を保持するようになったことと対になるテスト。
    #[test]
    fn test_judge_python_rc_user_upgrades_to_stable() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        // `>=2.0.0rc1` 相当: 比較基準は prerelease を保持した "2.0.0rc1"
        let spec = VersionSpec::new(VersionSpecKind::GreaterOrEqual, ">=2.0.0rc1", "2.0.0rc1")
            .with_prefix(">=");
        let dep = Dependency::new("django", spec, false, Language::Python);
        let versions = vec![
            make_version_info("2.0.0rc1", 30),
            make_version_info("2.0.0", 10), // 安定版が出ている
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update(), "rc 利用者は安定版へ昇格できるべき");
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "2.0.0");
        }
    }

    #[test]
    fn test_judge_python_rc_user_stays_when_no_stable() {
        // 安定版が無ければ rc のまま (より新しい rc があればそちらへ)
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let spec = VersionSpec::new(VersionSpecKind::GreaterOrEqual, ">=2.0.0rc1", "2.0.0rc1")
            .with_prefix(">=");
        let dep = Dependency::new("django", spec, false, Language::Python);
        let versions = vec![
            make_version_info("2.0.0rc1", 30),
            make_version_info("2.0.0rc2", 10),
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "2.0.0rc2");
        }
    }

    #[test]
    fn test_judge_python_local_version_uses_pep440_ordering() {
        let filter = UpdateFilter::new().with_include_pinned(true);
        let judge = UpdateJudge::new(filter);

        let spec =
            VersionSpec::new(VersionSpecKind::Exact, "==1.0+abc", "1.0+abc").with_prefix("==");
        let dep = Dependency::new("torch", spec, false, Language::Python);
        let versions = vec![
            make_version_info("1.0+abc.1", 30),
            make_version_info("1.0+1", 10), // 数値 local セグメントは英字より新しい
        ];

        let result = judge.judge(&dep, &versions);
        assert!(result.is_update());
        if let UpdateResult::Update { new_version, .. } = result {
            assert_eq!(new_version, "1.0+1");
        }
    }

    /// 回帰テスト (semver 11.4): プレリリース利用者が beta → alpha へ
    /// 実質ダウングレードされない (alpha.24 < beta.2)。
    #[test]
    fn test_judge_prerelease_user_not_downgraded_to_alpha() {
        let filter = UpdateFilter::new();
        let judge = UpdateJudge::new(filter);

        let spec = VersionSpec::new(VersionSpecKind::Caret, "^6.0.0-beta.2", "6.0.0-beta.2")
            .with_prefix("^");
        let dep = Dependency::new("some-lib", spec, false, Language::Node);
        let versions = vec![
            make_version_info("6.0.0-alpha.24", 5), // beta より古い段階
            make_version_info("6.0.0-beta.2", 10),
        ];

        let result = judge.judge(&dep, &versions);
        // beta.2 が最新 (alpha.24 < beta.2) なのでスキップする
        assert!(result.is_skip());
        if let UpdateResult::Skip { reason, .. } = result {
            assert_eq!(reason, SkipReason::AlreadyLatest);
        }
    }

    #[test]
    fn test_judge_ruby_unknown_prerelease_is_filtered_for_stable_user() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let dependency = make_dependency("rack", "0.9.0", Language::Ruby, false);
        let versions = vec![
            make_version_info("0.9.1", 10),
            make_version_info("1.0.zeta", 10),
        ];

        let result = judge.judge(&dependency, &versions);
        assert!(matches!(
            result,
            UpdateResult::Update { ref new_version, .. } if new_version == "0.9.1"
        ));
    }

    #[test]
    fn test_compare_dependency_versions_uses_ecosystem_rules() {
        use std::cmp::Ordering;

        let node = make_dependency("node", "1.0.0-1", Language::Node, false);
        assert_eq!(
            compare_dependency_versions(&node, "1.0.0-1", "1.0.0"),
            Ordering::Less
        );

        let ruby = make_dependency("ruby", "1.0.zeta", Language::Ruby, false);
        assert_eq!(
            compare_dependency_versions(&ruby, "1.0.zeta", "1.0"),
            Ordering::Less
        );

        let php = make_dependency("php", "1.0.0-p1", Language::Php, false);
        assert_eq!(
            compare_dependency_versions(&php, "1.0.0-p1", "1.0.0"),
            Ordering::Greater
        );

        let java = make_dependency("java", "1.0-rc", Language::Java, false);
        assert_eq!(
            compare_dependency_versions(&java, "1.0-zeta", "1.0-rc"),
            Ordering::Less
        );

        // mise は semver でない版 (4 セグメント) も順序付けできる必要がある
        let mise = make_dependency("mise", "26.0.2", Language::Mise, false);
        assert_eq!(
            compare_dependency_versions(&mise, "26.0.2", "26.0.2.1"),
            Ordering::Less
        );
    }

    /// mise 用の依存を組み立てる (ベンダー接頭辞は `prefix` に入る)
    fn make_mise_dependency(name: &str, raw: &str) -> Dependency {
        use crate::parser::VersionParser as _;
        let spec = crate::parser::MiseVersionParser
            .parse(raw)
            .expect("parsable mise version");
        Dependency::new(name, spec, false, Language::Mise)
    }

    #[test]
    fn mise_otp_release_stays_on_the_selected_build() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let versions = ["1.20.5", "1.20.5-otp-28", "1.20.6-otp-29"].map(VersionInfo::undated);
        for current in ["1.20.5", "1.20.5-otp-28", "1.20.5-otp-27"] {
            let dep = make_mise_dependency("elixir", current);
            assert!(!judge.judge(&dep, &versions).is_update(), "{current}");
        }
    }

    #[test]
    fn mise_updates_preserve_otp_and_v_spelling_in_both_manifests() {
        use crate::manifest::{ManifestParser, MiseParser};

        let judge = UpdateJudge::new(UpdateFilter::new());
        for (input, candidates, expected) in [
            (
                "elixir  1.20.5-otp-28 # build\n",
                ["1.20.6-otp-28", "1.21.0", "1.22.0-rc.1-otp-28"],
                "elixir  1.20.6-otp-28 # build\n",
            ),
            (
                "[tools]\nshellcheck = 'v0.10.0'\n",
                ["0.11.0", "v0.12.0-rc.1", "other-1.0.0"],
                "[tools]\nshellcheck = 'v0.11.0'\n",
            ),
            (
                "[tools]\n'go:example.org/tool' = 'prefix:v1.2'\n",
                ["v1.3.4", "v1.4.0-otp-29", "v1.4.0-rc.1"],
                "[tools]\n'go:example.org/tool' = 'prefix:v1.3'\n",
            ),
            (
                "shellcheck 0.10.0\n",
                ["v0.11.0", "v0.12.0-rc.1", "vendor-1.0.0"],
                "shellcheck 0.11.0\n",
            ),
        ] {
            let deps = MiseParser.parse(input).unwrap();
            assert_eq!(deps.len(), 1, "{input}");
            let dep = &deps[0];
            let versions = candidates.map(VersionInfo::undated);
            let UpdateResult::Update { new_version, .. } = judge.judge(dep, &versions) else {
                panic!("expected update for {input}");
            };
            let written = MiseParser
                .update_version(input, &dep.name, &new_version)
                .unwrap();
            assert_eq!(written, expected);
            let updated = MiseParser.parse(&written).unwrap();
            assert!(!judge.judge(&updated[0], &versions).is_update());
        }
    }

    #[test]
    fn project_change_limit_only_applies_to_the_named_mise_tool() {
        let filter = UpdateFilter::new().with_max_change(ChangeLevel::Minor);
        let judge = UpdateJudge::new(filter).with_mise_change_limits(BTreeMap::from([
            ("python".into(), ChangeLevel::Patch),
            ("node".into(), ChangeLevel::Major),
        ]));
        let versions = ["3.14.10", "3.14.12", "3.15.0", "4.0.0"].map(VersionInfo::undated);
        for (dep, expected) in [
            (make_mise_dependency("python", "3.14.10"), "3.14.12"),
            (make_mise_dependency("node", "3.14.10"), "4.0.0"),
            (make_mise_dependency("uv", "3.14.10"), "3.15.0"),
            (
                make_dependency("python", "3.14.10", Language::Python, false),
                "3.15.0",
            ),
        ] {
            let result = judge.judge(&dep, &versions);
            assert!(
                matches!(&result, UpdateResult::Update { new_version, .. } if new_version == expected),
                "{result:?}"
            );
        }
    }

    #[test]
    fn mise_python_prefix_must_resolve_to_a_compatible_version() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let python = make_mise_dependency("python", "prefix:3.12");
        let versions = ["3.14.11", "3.13.9", "3.14.10", "3.15.0"].map(VersionInfo::undated);
        for (requirement, expected) in [
            (">=3.13,<3.15,!=3.14.11", "3.13.9"),
            ("~=3.14.0,!=3.14.10", "3.14.11"),
        ] {
            let requirement = requirement.parse().unwrap();
            let result = judge.judge_with_requires_python(&python, &versions, Some(&requirement));
            assert!(
                matches!(result, UpdateResult::Update { new_version, .. } if new_version == expected)
            );
        }
    }

    #[test]
    fn mise_unknown_newer_date_is_reported_when_other_versions_are_dated() {
        let now = fixed_time();
        let dep = make_mise_dependency("python", "3.14.7");
        let versions = vec![
            VersionInfo::new("3.14.7", now - chrono::Duration::days(60)),
            VersionInfo::undated("3.15.0"),
        ];
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(std::time::Duration::from_secs(14 * 86400)),
            now,
        );

        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::ReleaseDateUnknown(version),
                ..
            } if version == "3.15.0"
        ));
        assert!(matches!(
            UpdateJudge::with_time(UpdateFilter::new(), now).judge(&dep, &versions),
            UpdateResult::Update {
                new_version,
                released_at: None,
                ..
            } if new_version == "3.15.0"
        ));
    }

    #[test]
    fn mise_all_unknown_dates_keep_backend_without_dates_updatable() {
        let now = fixed_time();
        let dep = make_mise_dependency("tool", "1.0.0");
        let versions = vec![VersionInfo::undated("1.0.0"), VersionInfo::undated("1.1.0")];
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(std::time::Duration::from_secs(14 * 86400)),
            now,
        );
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Update {
                new_version,
                released_at: None,
                ..
            } if new_version == "1.1.0"
        ));
    }

    #[test]
    fn mise_date_coverage_is_scoped_to_selected_vendor() {
        let now = fixed_time();
        let dep = make_mise_dependency("java", "temurin-21.0.5");
        let versions = vec![
            VersionInfo::undated("temurin-21.0.5"),
            VersionInfo::undated("temurin-21.0.9"),
            VersionInfo::new("zulu-27.0.0", now - chrono::Duration::days(30)),
        ];
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(std::time::Duration::from_secs(14 * 86400)),
            now,
        );
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Update {
                new_version,
                released_at: None,
                ..
            } if new_version == "21.0.9"
        ));
    }

    #[test]
    fn mise_prefers_older_dated_update_over_unknown_newer_version() {
        let now = fixed_time();
        let dep = make_mise_dependency("python", "3.14.0");
        let versions = vec![
            VersionInfo::new("3.14.0", now - chrono::Duration::days(90)),
            VersionInfo::new("3.14.7", now - chrono::Duration::days(30)),
            VersionInfo::undated("3.15.0"),
        ];
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(std::time::Duration::from_secs(14 * 86400)),
            now,
        );
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Update { new_version, .. } if new_version == "3.14.7"
        ));
    }

    #[test]
    fn registries_with_release_dates_do_not_accept_unknown_dates_with_age() {
        let now = fixed_time();
        let dep = make_dependency("package", "1.0.0", Language::Php, false);
        let versions = vec![VersionInfo::undated("2.0.0")];
        let judge = UpdateJudge::with_time(
            UpdateFilter::new().with_min_age(std::time::Duration::from_secs(14 * 86400)),
            now,
        );
        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::ReleaseDateUnknown(version),
                ..
            } if version == "2.0.0"
        ));
    }

    /// `temurin-21.0.5` の利用者が別ベンダー (`zulu-`) や接頭辞なしの版へ
    /// 飛ばされないこと。`mise ls-remote java` は 3000 件超の大半が
    /// ベンダー付きなので、ここを外すと毎回まったく別の JDK に書き換わる。
    #[test]
    fn test_judge_mise_keeps_vendor_prefix() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let dep = make_mise_dependency("java", "temurin-21.0.5");
        let versions = vec![
            make_version_info("temurin-21.0.9", 30),
            make_version_info("zulu-27.0.0", 10),
            make_version_info("27.0.0", 10),
        ];

        let result = judge.judge(&dep, &versions);
        match result {
            UpdateResult::Update { new_version, .. } => {
                // 判定・書き戻しに使うのは数値部。接頭辞はマニフェスト書き込み時に復元される
                assert_eq!(new_version, "21.0.9");
                assert_eq!(
                    dep.version_spec.format_updated(&new_version),
                    "temurin-21.0.9"
                );
            }
            other => panic!("expected update, got {:?}", other),
        }
    }

    /// 接頭辞なしの指定はベンダー付きの候補を拾わない
    #[test]
    fn test_judge_mise_plain_version_ignores_vendor_candidates() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let dep = make_mise_dependency("java", "21.0.5");
        let versions = vec![
            make_version_info("21.0.9", 30),
            make_version_info("zulu-27.0.0", 10),
        ];

        match judge.judge(&dep, &versions) {
            UpdateResult::Update { new_version, .. } => assert_eq!(new_version, "21.0.9"),
            other => panic!("expected update, got {:?}", other),
        }
    }

    /// 同じベンダーの候補が 1 件も無ければ更新しない (別ベンダーへ乗り換えない)
    #[test]
    fn test_judge_mise_without_matching_vendor_skips() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let dep = make_mise_dependency("java", "temurin-21.0.5");
        let versions = vec![make_version_info("zulu-27.0.0", 10)];

        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Skip {
                reason: SkipReason::NoSuitableVersion,
                ..
            }
        ));
    }

    /// 部分指定 (`node = "26"`) は更新後もセグメント数を保つ
    #[test]
    fn test_judge_mise_prefix_keeps_segment_count() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let dep = make_mise_dependency("node", "26");
        let versions = vec![make_version_info("27.1.0", 30)];

        match judge.judge(&dep, &versions) {
            UpdateResult::Update { new_version, .. } => {
                assert_eq!(dep.version_spec.format_updated(&new_version), "27");
            }
            other => panic!("expected update, got {:?}", other),
        }
    }

    /// mise は always_pinned なので `--include-pinned` なしでも完全一致指定を更新する
    #[test]
    fn test_judge_mise_exact_pin_updates_without_include_pinned() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let dep = make_mise_dependency("node", "26.7.0");
        let versions = vec![make_version_info("26.8.1", 30)];

        assert!(matches!(
            judge.judge(&dep, &versions),
            UpdateResult::Update { .. }
        ));
    }

    #[test]
    fn test_judge_semver_numeric_prerelease_is_filtered_for_stable_user() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let dep = make_dependency("demo", "0.9.0", Language::Node, false);
        let result = judge.judge(&dep, &[make_version_info("1.0.0-1", 10)]);

        assert!(matches!(
            result,
            UpdateResult::Skip {
                reason: SkipReason::NoSuitableVersion,
                ..
            }
        ));
    }

    #[test]
    fn test_judge_semver_numeric_prerelease_upgrades_to_stable() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let dep = make_dependency("demo", "1.0.0-1", Language::Rust, false);
        let versions = vec![
            make_version_info("1.0.0-1", 20),
            make_version_info("1.0.0", 10),
        ];
        let result = judge.judge(&dep, &versions);

        assert!(matches!(
            result,
            UpdateResult::Update { ref new_version, .. } if new_version == "1.0.0"
        ));
    }

    #[test]
    fn test_judge_gradle_does_not_downgrade_rc_to_ordinary_qualifier() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let dep = make_dependency("org.example:demo", "1.0-rc", Language::Java, false);
        let versions = vec![
            make_version_info("1.0-zeta", 10),
            make_version_info("1.0-rc", 20),
        ];
        let result = judge.judge(&dep, &versions);

        assert!(matches!(
            result,
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                ..
            }
        ));
    }

    #[test]
    fn test_judge_composer_patch_alias_is_not_downgraded() {
        let judge = UpdateJudge::new(UpdateFilter::new());
        let dep = make_dependency("vendor/demo", "1.0.0-p1", Language::Php, false);
        let versions = vec![make_version_info("1.0.0", 10)];
        let result = judge.judge(&dep, &versions);

        assert!(matches!(
            result,
            UpdateResult::Skip {
                reason: SkipReason::AlreadyLatest,
                ..
            }
        ));
    }
}
