//! 機械処理用 JSON 出力フォーマッタ
//!
//! このモジュールが提供するもの:
//! - 更新結果の JSON シリアライズ
//! - ファイルごとの構造化された更新/スキップ情報

#[cfg(test)]
use crate::domain::Language;
use crate::domain::{
    CargoRequirementConflict, GitReference, ManifestUpdateResult, SkipReason, SubmoduleResult,
    UpdateResult, UpdateSummary,
};
use crate::orchestrator::OrchestratorResult;
use crate::output::{OutputFormatter, Verbosity};
use serde::Serialize;
use std::io::Write;

/// 機械可読出力用 JSON フォーマッタ
pub struct JsonFormatter {
    /// 詳細度レベルが出力の詳細さに影響
    verbosity: Verbosity,
}

impl JsonFormatter {
    /// 新しい JSON フォーマッタを作成
    pub fn new(verbosity: Verbosity) -> Self {
        Self { verbosity }
    }
}

/// 全結果の JSON 表現
#[derive(Serialize)]
struct JsonOutput<'a> {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lock_refreshes: Vec<crate::domain::LockRefreshResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lock_age_failures: Vec<crate::domain::LockAgeFailure>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lock_age_exemptions: &'a Vec<crate::domain::LockAgeExemption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    submodules: Option<&'a [SubmoduleResult]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    github_actions: Option<&'a [crate::domain::WorkflowResult]>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    package_manager_syncs: Vec<JsonPackageManagerSync<'a>>,
    /// dry-run だったかどうか
    dry_run: bool,
    /// サマリ統計
    summary: JsonSummary,
    /// マニフェストごとの結果
    manifests: Vec<JsonManifest<'a>>,
    /// 発生したエラー
    #[serde(skip_serializing_if = "Vec::is_empty")]
    errors: &'a Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    diagnostics: Vec<Diagnostic<'a>>,
}

#[derive(Serialize)]
struct Diagnostic<'a> {
    severity: &'static str,
    message: &'a str,
}

#[derive(Serialize)]
struct JsonPackageManagerSync<'a> {
    path: String,
    from: &'a str,
    to: &'a str,
}

/// サマリ統計の JSON 表現
#[derive(Serialize)]
struct JsonSummary {
    /// 更新の総数 (書き込めなかった更新は数えない)
    updates: usize,
    /// 書き込めなかった更新の総数
    failed: usize,
    /// スキップの総数
    skips: usize,
    /// 言語別の内訳
    #[serde(skip_serializing_if = "Vec::is_empty")]
    by_language: Vec<JsonLanguageSummary>,
}

/// 言語別サマリの JSON 表現
#[derive(Serialize)]
struct JsonLanguageSummary {
    /// 言語名
    language: String,
    /// 更新数 (書き込めなかった更新は数えない)
    updates: usize,
    /// 書き込めなかった更新の数
    failed: usize,
    /// スキップ数
    skips: usize,
}

/// マニフェスト結果の JSON 表現
#[derive(Serialize)]
struct JsonManifest<'a> {
    age_seconds: Option<u64>,
    age_source: Option<&'a str>,
    /// マニフェストファイルのパス
    path: String,
    /// マニフェストの言語
    language: String,
    /// 更新のリスト (書き込めなかった更新は含めない)
    #[serde(serialize_with = "serialize_updates")]
    updates: &'a ManifestUpdateResult,
    /// 書き込めなかった更新のリスト。各要素の `error` に理由が入る
    #[serde(serialize_with = "serialize_failed")]
    failed: &'a ManifestUpdateResult,
    /// スキップのリスト (OSV の候補枯渇は常時、それ以外は verbose のみ)
    #[serde(skip_serializing_if = "JsonSkips::is_empty")]
    skips: JsonSkips<'a>,
}

/// 更新の JSON 表現
#[derive(Serialize)]
struct JsonUpdate<'a> {
    manifest_name: &'a str,
    osv_checked: bool,
    osv_skipped: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    released_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    osv_risk_tradeoff: Option<&'a crate::osv::RiskTradeoff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    age_exemption: Option<&'a crate::update::AgeExemption>,
    /// 同じ Cargo workspace の直接依存の要求に合わせて、judge の更新先から下げた理由 (#236)
    #[serde(skip_serializing_if = "Option::is_none")]
    cargo_requirement: Option<&'a CargoRequirementConflict>,
    /// パッケージ名
    name: &'a str,
    /// 種別: `registry` または `git`
    kind: &'static str,
    /// 旧バージョン
    from: String,
    /// 新バージョン
    to: String,
    /// 開発依存かどうか
    dev: bool,
    /// git 依存の場合のリポジトリ URL
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    /// git 依存の場合の参照情報 (type/value)
    #[serde(skip_serializing_if = "Option::is_none")]
    reference: Option<JsonGitReference>,
    /// マニフェストへ書き込めなかった理由 (`failed` の要素だけ)
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

/// git 参照の JSON 表現 (branch/tag/rev/default_branch)
#[derive(Serialize)]
struct JsonGitReference {
    #[serde(rename = "type")]
    ref_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
}

impl JsonGitReference {
    fn from_reference(reference: &GitReference) -> Self {
        match reference {
            GitReference::Branch(b) => Self {
                ref_type: "branch",
                value: Some(b.clone()),
            },
            GitReference::Tag(t) => Self {
                ref_type: "tag",
                value: Some(t.clone()),
            },
            GitReference::Rev(r) => Self {
                ref_type: "rev",
                value: Some(r.clone()),
            },
            GitReference::DefaultBranch => Self {
                ref_type: "default_branch",
                value: None,
            },
        }
    }
}

/// スキップの JSON 表現
#[derive(Serialize)]
struct JsonSkip<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    age_exemption: Option<&'a crate::update::AgeExemption>,
    /// パッケージ名
    name: &'a str,
    /// 現在のバージョン
    version: String,
    /// スキップ理由
    reason: String,
    /// 現在版自身の公開日時 (ISO 8601)。不明な場合と浮動指定では省略
    #[serde(skip_serializing_if = "Option::is_none")]
    released_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    osv: Option<&'a crate::domain::OsvBlocked>,
    /// Cargo の直接依存の要求で据え置いた理由 (#236)
    #[serde(skip_serializing_if = "Option::is_none")]
    cargo_requirement: Option<&'a CargoRequirementConflict>,
}

impl JsonFormatter {
    /// スキップ理由を文字列に変換
    fn skip_reason_to_string(reason: &SkipReason) -> String {
        match reason {
            SkipReason::Pinned => "pinned".to_string(),
            SkipReason::AlreadyLatest => "already_latest".to_string(),
            SkipReason::CurrentVersionTooRecent => "current_version_too_recent".to_string(),
            SkipReason::Excluded => "excluded".to_string(),
            SkipReason::NotInOnlyList => "not_in_only_list".to_string(),
            SkipReason::PnpmOverride(message) => format!("pnpm_override: {message}"),
            SkipReason::NuGetLegacy => "packages_config: use nuget update".into(),
            SkipReason::GradleWrapperChecksum => "gradle_wrapper_checksum".to_string(),
            SkipReason::NonPublicSource(origin) => format!("non_public_source: {origin}"),
            SkipReason::SourceUnverified(reason) => format!("source_unverified: {reason}"),
            SkipReason::FetchFailed(msg) => format!("fetch_failed: {}", msg),
            SkipReason::LanguageFiltered => "language_filtered".to_string(),
            SkipReason::NoSuitableVersion => "no_suitable_version".to_string(),
            SkipReason::KnownVulnerabilities(_) => "known_vulnerabilities".to_string(),
            SkipReason::ReleaseDateUnknown(version) => {
                format!("release_date_unknown: {version}")
            }
            SkipReason::ReleaseDateUnchecked(version) => {
                format!("release_date_unchecked: {version}")
            }
            SkipReason::ParseError(msg) => format!("parse_error: {}", msg),
            SkipReason::ChangeLevelLimited(level) => format!("change_level_limited: {}", level),
            SkipReason::TauriSync(series) => format!("tauri_sync: {series}"),
            // 中身は `cargo_requirement` に構造化して出す (OSV の `osv` と同じ扱い)
            SkipReason::CargoRequirement(_) => "cargo_requirement".to_string(),
        }
    }

    /// 更新 1 件を JSON 表現に変換する (`Skip` 結果は `None`)
    fn update_to_json(result: &UpdateResult) -> Option<JsonUpdate<'_>> {
        let UpdateResult::Update {
            dependency,
            new_version,
            released_at,
            osv_checked,
            osv_skipped,
            age_exemption,
            write_error,
            osv_risk_tradeoff,
            cargo_requirement,
            ..
        } = result
        else {
            return None;
        };
        if let Some(git) = &dependency.git_source {
            let from = match &git.reference {
                GitReference::Tag(t) => t.clone(),
                _ => git.current_commit.clone().unwrap_or_default(),
            };
            Some(JsonUpdate {
                manifest_name: dependency.manifest_name(),
                released_at: *released_at,
                osv_checked: *osv_checked,
                osv_skipped,
                osv_risk_tradeoff: osv_risk_tradeoff.as_ref(),
                age_exemption: age_exemption.as_ref(),
                cargo_requirement: cargo_requirement.as_ref(),
                name: &dependency.name,
                kind: "git",
                from,
                to: new_version.clone(),
                dev: dependency.is_dev,
                // URL に埋め込まれたアクセストークンを伏せる。
                // fetch 成功時の Update は GitRemoteError を経由しないため、
                // エラー側の伏せ字が効かず、ここが唯一の未伏せ出力経路だった
                // (CI の JSON 成果物・ログにトークンが残る)。
                source: Some(crate::registry::redact_url(&git.url)),
                reference: Some(JsonGitReference::from_reference(&git.reference)),
                error: write_error.as_deref(),
            })
        } else {
            Some(JsonUpdate {
                manifest_name: dependency.manifest_name(),
                released_at: *released_at,
                osv_checked: *osv_checked,
                osv_skipped,
                osv_risk_tradeoff: osv_risk_tradeoff.as_ref(),
                age_exemption: age_exemption.as_ref(),
                cargo_requirement: cargo_requirement.as_ref(),
                name: &dependency.name,
                kind: "registry",
                from: super::registry_version(dependency, None),
                to: super::registry_version(dependency, Some(new_version)),
                dev: dependency.is_dev,
                source: None,
                reference: None,
                error: write_error.as_deref(),
            })
        }
    }

    fn manifest_to_json<'a>(&self, manifest: &'a ManifestUpdateResult) -> JsonManifest<'a> {
        JsonManifest {
            age_seconds: manifest.age_seconds,
            age_source: manifest.age_source.as_deref(),
            path: manifest.path.display().to_string(),
            language: manifest.language.display_name().to_string(),
            updates: manifest,
            failed: manifest,
            skips: JsonSkips {
                manifest,
                verbosity: self.verbosity,
            },
        }
    }
}

// 配列を作り置きせず、表示用に整えた値を 1 件ずつシリアライザへ送る。
fn serialize_updates<S: serde::Serializer>(
    manifest: &ManifestUpdateResult,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(manifest.updates().filter_map(JsonFormatter::update_to_json))
}

fn serialize_failed<S: serde::Serializer>(
    manifest: &ManifestUpdateResult,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(
        manifest
            .failed_updates()
            .filter_map(JsonFormatter::update_to_json),
    )
}

struct JsonSkips<'a> {
    manifest: &'a ManifestUpdateResult,
    verbosity: Verbosity,
}

impl JsonSkips<'_> {
    fn visible(&self) -> impl Iterator<Item = &UpdateResult> {
        let manifest = self.manifest;
        manifest.skips().filter(|result| {
            // OSV の候補枯渇と Cargo の要求による据え置きは、利用者が手を打つ診断なので常に出す
            self.verbosity == Verbosity::Verbose
                || result.git_age_notice()
                || (manifest.language == crate::domain::Language::NuGet
                    && matches!(
                        result,
                        UpdateResult::Skip {
                            reason: SkipReason::NonPublicSource(_)
                                | SkipReason::SourceUnverified(_),
                            ..
                        }
                    ))
                || matches!(
                    result,
                    UpdateResult::Skip {
                        reason: SkipReason::KnownVulnerabilities(_)
                            | SkipReason::NuGetLegacy
                            | SkipReason::CargoRequirement(_),
                        ..
                    }
                )
        })
    }

    fn is_empty(&self) -> bool {
        self.visible().next().is_none()
    }
}

impl Serialize for JsonSkips<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.visible().filter_map(|result| {
            if let UpdateResult::Skip {
                dependency,
                reason,
                released_at,
                age_exemption,
            } = result
            {
                Some(JsonSkip {
                    age_exemption: age_exemption.as_ref(),
                    name: &dependency.name,
                    // `updates[].from` とテキストの出力と同じく元の表記 (Go の `v1.6.0`) を出す。
                    // 以前は比較用の版を出していたので `v` が落ち、同じ依存の書式が割れていた (#179)
                    version: super::registry_version(dependency, None),
                    reason: JsonFormatter::skip_reason_to_string(reason),
                    released_at: released_at.map(|d| d.to_rfc3339()),
                    osv: match reason {
                        SkipReason::KnownVulnerabilities(diagnostic) => Some(diagnostic),
                        _ => None,
                    },
                    cargo_requirement: match reason {
                        SkipReason::CargoRequirement(conflict) => Some(conflict),
                        _ => None,
                    },
                })
            } else {
                None
            }
        }))
    }
}

// flush は呼び出し側で行う。途中で書き込みに失敗した場合は Drop 時にも再送しない。
fn write_json(writer: &mut dyn Write, output: &impl Serialize) -> std::io::Result<()> {
    let mut buffer = std::io::BufWriter::new(writer);
    let written = serde_json::to_writer_pretty(&mut buffer, output)
        .map_err(std::io::Error::from)
        .and_then(|()| buffer.write_all(b"\n"));
    let (writer, tail) = buffer.into_parts();
    written?;
    writer.write_all(&tail.map_err(std::io::Error::other)?)
}

impl OutputFormatter for JsonFormatter {
    fn format(&self, result: &OrchestratorResult, writer: &mut dyn Write) -> std::io::Result<()> {
        let updates = result.summary.total_updates();
        let failed = result.summary.total_failed();
        let skips = result.summary.total_skips();

        let by_language: Vec<JsonLanguageSummary> = if self.verbosity == Verbosity::Verbose {
            result
                .summary
                .language_breakdown()
                .into_iter()
                .map(|counts| JsonLanguageSummary {
                    language: counts.language.display_name().to_string(),
                    updates: counts.updates,
                    failed: counts.failed,
                    skips: counts.skips,
                })
                .collect()
        } else {
            Vec::new()
        };

        let messages: Vec<_> = result.errors.iter().map(ToString::to_string).collect();
        let output = JsonOutput {
            submodules: result.summary.submodules.as_deref(),
            github_actions: result.summary.github_actions.as_deref(),
            package_manager_syncs: result
                .package_manager_syncs()
                .map(|sync| JsonPackageManagerSync {
                    path: crate::user_path::display(&sync.path).to_string(),
                    from: &sync.from,
                    to: &sync.to,
                })
                .collect(),
            // 再解決の単位のディレクトリは正規化されている。テキストと同じく `\\?\` を外す (#148)
            lock_refreshes: result
                .summary
                .lock_refreshes
                .iter()
                .map(|refresh| crate::domain::LockRefreshResult {
                    directory: crate::user_path::for_display(&refresh.directory).into_owned(),
                    ..refresh.clone()
                })
                .collect(),
            lock_age_exemptions: &result.summary.lock_age_exemptions,
            lock_age_failures: result
                .summary
                .lock_age_failures
                .iter()
                .map(|failure| crate::domain::LockAgeFailure {
                    directory: crate::user_path::for_display(&failure.directory).into_owned(),
                    ..failure.clone()
                })
                .collect(),
            dry_run: result.summary.dry_run,
            summary: JsonSummary {
                updates,
                failed,
                skips,
                by_language,
            },
            manifests: result
                .summary
                .manifests
                .iter()
                .map(|m| self.manifest_to_json(m))
                .collect(),
            errors: &messages,
            diagnostics: result
                .errors
                .iter()
                .zip(&messages)
                .map(|(e, message)| Diagnostic {
                    severity: match e {
                        crate::orchestrator::OrchestratorError::OsvCandidateExcluded { .. } => {
                            "notice"
                        }
                        e if e.is_warning() => "warning",
                        _ => "error",
                    },
                    message,
                })
                .collect(),
        };

        write_json(writer, &output)
    }

    fn format_summary(
        &self,
        summary: &UpdateSummary,
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        let output = JsonSummary {
            updates: summary.total_updates(),
            failed: summary.total_failed(),
            skips: summary.total_skips(),
            by_language: Vec::new(),
        };

        write_json(writer, &output)
    }

    fn format_manifest(
        &self,
        manifest: &ManifestUpdateResult,
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        let output = self.manifest_to_json(manifest);

        write_json(writer, &output)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn exemption_evidence_is_visible_in_json_and_text_only_when_used() {
        let exemption = crate::update::AgeExemption {
            identity: "github:example-dev".into(),
            evidence: "crates_io_publisher".into(),
        };
        let mut manifest =
            ManifestUpdateResult::new(std::path::PathBuf::from("Cargo.toml"), Language::Rust);
        manifest.add_result(
            UpdateResult::update(sample_dependency("library", "1.0.0"), "1.1.0")
                .with_age_exemption(Some(exemption.clone())),
        );
        manifest.add_result(UpdateResult::update(
            sample_dependency("ordinary", "1.0.0"),
            "1.1.0",
        ));
        let output = JsonFormatter::new(Verbosity::Normal).manifest_to_json(&manifest);
        let json = serde_json::to_value(output).unwrap();
        assert_eq!(
            json["updates"][0]["age_exemption"]["identity"],
            exemption.identity
        );
        assert!(json["updates"][1].get("age_exemption").is_none());
        let mut text = Vec::new();
        crate::output::TextFormatter::with_color(Verbosity::Normal, false, false)
            .format_manifest(&manifest, &mut text)
            .unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("age exempt: github:example-dev (crates_io_publisher)"));
        assert_eq!(text.matches("age exempt:").count(), 1);
    }

    use super::*;
    use crate::domain::{Dependency, GitSource, VersionSpec, VersionSpecKind};
    use std::path::PathBuf;

    fn sample_dependency(name: &str, version: &str) -> Dependency {
        let spec = VersionSpec::new(VersionSpecKind::Caret, format!("^{}", version), version)
            .with_prefix("^");
        Dependency::new(name, spec, false, Language::Node)
    }

    #[test]
    fn updates_expose_the_selected_versions_evidence() {
        let update = UpdateResult::update_with_date(
            sample_dependency("sample", "1.0.0"),
            "1.2.0",
            chrono::Utc::now(),
        )
        .with_osv_checked(true)
        .with_osv_skipped(vec!["1.3.0 (TEST-1)".into()]);
        let json = serde_json::to_value(JsonFormatter::update_to_json(&update).unwrap()).unwrap();
        assert_eq!(json["manifest_name"], "sample");
        assert_eq!(json["osv_checked"], true);
        assert_eq!(json["osv_skipped"][0], "1.3.0 (TEST-1)");
        assert!(json["released_at"].is_string());
    }

    fn create_test_result() -> OrchestratorResult {
        let mut summary = UpdateSummary::new(false);
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("package.json"), Language::Node);

        let dep1 = sample_dependency("lodash", "4.17.21");
        manifest.add_result(UpdateResult::update(dep1, "4.18.0"));

        let dep2 = sample_dependency("express", "4.18.0");
        manifest.add_result(UpdateResult::skip(dep2, SkipReason::AlreadyLatest));

        summary.add_manifest(manifest);

        OrchestratorResult {
            summary,
            write_results: Vec::new(),
            errors: Vec::new(),
        }
    }

    #[test]
    fn test_json_formatter_new() {
        let formatter = JsonFormatter::new(Verbosity::Normal);
        assert_eq!(formatter.verbosity, Verbosity::Normal);
    }

    #[test]
    fn test_skip_reason_to_string() {
        assert_eq!(
            JsonFormatter::skip_reason_to_string(&SkipReason::Pinned),
            "pinned"
        );
        assert_eq!(
            JsonFormatter::skip_reason_to_string(&SkipReason::AlreadyLatest),
            "already_latest"
        );
        assert_eq!(
            JsonFormatter::skip_reason_to_string(&SkipReason::Excluded),
            "excluded"
        );
    }

    #[test]
    fn mise_reports_keep_the_written_v_and_otp_build() {
        for (current, candidate, target) in [
            ("v0.10.0", "0.11.0", "v0.11.0"),
            ("1.20.5-otp-28", "1.20.6", "1.20.6-otp-28"),
        ] {
            let spec = crate::parser::get_parser(Language::Mise)
                .parse(current)
                .unwrap();
            let dep = Dependency::production("tool", spec, Language::Mise);
            let mut manifest =
                ManifestUpdateResult::new(PathBuf::from("mise.toml"), Language::Mise);
            manifest.add_result(UpdateResult::skip_already_latest(dep.clone()));
            manifest.add_result(UpdateResult::update(dep, candidate));
            let output = JsonFormatter::new(Verbosity::Verbose).manifest_to_json(&manifest);
            let json = serde_json::to_value(output).unwrap();
            assert_eq!(json["skips"][0]["version"], current);
            assert_eq!(json["updates"][0]["from"], current);
            assert_eq!(json["updates"][0]["to"], target);
            let mut text = Vec::new();
            crate::output::TextFormatter::with_color(Verbosity::Verbose, false, false)
                .format_manifest(&manifest, &mut text)
                .unwrap();
            let text = String::from_utf8(text).unwrap();
            assert!(text.contains(&format!("{current} -> {target}")), "{text}");
        }
    }

    /// 回帰テスト (#179): スキップの `version` も、`updates[].from` と同じく元の表記
    /// (Go の `v` 接頭辞) を出す
    #[test]
    fn skipped_versions_keep_their_written_prefix_like_updates() {
        let spec = crate::parser::get_parser(Language::Go)
            .parse("v1.6.0")
            .unwrap();
        let dependency = Dependency::new("github.com/google/uuid", spec, false, Language::Go);
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("go.mod"), Language::Go);
        manifest.add_result(UpdateResult::skip_already_latest(dependency.clone()));
        manifest.add_result(UpdateResult::update(dependency, "v1.7.0".to_string()));
        let output = serde_json::to_value(
            JsonFormatter::new(Verbosity::Verbose).manifest_to_json(&manifest),
        )
        .unwrap();
        assert_eq!(output["skips"][0]["version"], "v1.6.0");
        assert_eq!(output["updates"][0]["from"], "v1.6.0");
    }

    #[test]
    fn current_release_age_skip_is_visible_in_verbose_json() {
        use chrono::TimeZone;
        let date = chrono::Utc.with_ymd_and_hms(2024, 5, 30, 12, 0, 0).unwrap();
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("package.json"), Language::Node);
        manifest.add_result(UpdateResult::skip_with_optional_date(
            sample_dependency("library", "2.0.0"),
            SkipReason::CurrentVersionTooRecent,
            Some(date),
        ));
        manifest.add_result(UpdateResult::skip_already_latest(sample_dependency(
            "undated-library",
            "1.0.0",
        )));
        let output = serde_json::to_value(
            JsonFormatter::new(Verbosity::Verbose).manifest_to_json(&manifest),
        )
        .unwrap();
        assert_eq!(output["skips"][0]["version"], "2.0.0");
        assert_eq!(output["skips"][0]["reason"], "current_version_too_recent");
        assert_eq!(output["skips"][0]["released_at"], date.to_rfc3339());
        assert!(output["skips"][1].get("released_at").is_none());
        let normal =
            serde_json::to_value(JsonFormatter::new(Verbosity::Normal).manifest_to_json(&manifest))
                .unwrap();
        assert!(normal.get("skips").is_none());
    }

    #[test]
    fn buffered_json_matches_pretty_output_and_propagates_broken_pipe() {
        let value = vec!["a\nあ".repeat(20); 1200];
        let mut expected = serde_json::to_vec_pretty(&value).unwrap();
        expected.push(b'\n');
        let mut actual = Vec::new();
        write_json(&mut actual, &value).unwrap();
        assert_eq!(actual, expected);

        #[derive(Default)]
        struct Closed(usize);
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                self.0 += 1;
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut closed = Closed::default();
        let error = write_json(&mut closed, &value).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(closed.0, 1);
    }

    #[test]
    fn test_format_json() {
        let formatter = JsonFormatter::new(Verbosity::Normal);
        let result = create_test_result();
        let mut output = Vec::new();

        formatter.format(&result, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        // 有効な JSON であることを検証
        let parsed: serde_json::Value = serde_json::from_str(&output_str).unwrap();

        assert_eq!(parsed["dry_run"], false);
        assert_eq!(parsed["summary"]["updates"], 1);
        assert_eq!(parsed["summary"]["skips"], 1);
        assert_eq!(parsed["manifests"][0]["path"], "package.json");
        assert_eq!(parsed["manifests"][0]["updates"][0]["name"], "lodash");
        assert_eq!(parsed["manifests"][0]["updates"][0]["from"], "4.17.21");
        assert_eq!(parsed["manifests"][0]["updates"][0]["to"], "4.18.0");
    }

    #[test]
    fn test_format_json_verbose() {
        let formatter = JsonFormatter::new(Verbosity::Verbose);
        let result = create_test_result();
        let mut output = Vec::new();

        formatter.format(&result, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&output_str).unwrap();

        // verbose モードではスキップが含まれるべき
        assert!(
            !parsed["manifests"][0]["skips"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(parsed["manifests"][0]["skips"][0]["name"], "express");
        assert_eq!(
            parsed["manifests"][0]["skips"][0]["reason"],
            "already_latest"
        );

        // 言語別内訳が含まれるべき
        assert!(
            !parsed["summary"]["by_language"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_format_json_quiet() {
        let formatter = JsonFormatter::new(Verbosity::Quiet);
        let result = create_test_result();
        let mut output = Vec::new();

        formatter.format(&result, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&output_str).unwrap();

        // quiet モードではスキップが含まれないべき (フィールドが省略または空)
        let skips = &parsed["manifests"][0]["skips"];
        assert!(skips.is_null() || skips.as_array().map(|a| a.is_empty()).unwrap_or(true));
    }

    #[test]
    fn test_format_summary() {
        let formatter = JsonFormatter::new(Verbosity::Normal);
        let summary = UpdateSummary::new(false);
        let mut output = Vec::new();

        formatter.format_summary(&summary, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&output_str).unwrap();
        assert_eq!(parsed["updates"], 0);
        assert_eq!(parsed["skips"], 0);
    }

    #[test]
    fn test_format_manifest_json() {
        // 単一マニフェストのJSON出力を確認
        let formatter = JsonFormatter::new(Verbosity::Normal);
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("Cargo.toml"), Language::Rust);
        let dep = sample_dependency("serde", "1.0.0");
        manifest.add_result(UpdateResult::update(dep, "1.1.0"));

        let mut output = Vec::new();
        formatter.format_manifest(&manifest, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&output_str).unwrap();
        assert_eq!(parsed["path"], "Cargo.toml");
        assert_eq!(parsed["language"], "Rust");
        assert_eq!(parsed["updates"][0]["name"], "serde");
        assert_eq!(parsed["updates"][0]["from"], "1.0.0");
        assert_eq!(parsed["updates"][0]["to"], "1.1.0");
    }

    #[test]
    fn test_format_json_dry_run() {
        // dry-run フラグの出力確認
        let formatter = JsonFormatter::new(Verbosity::Normal);
        let summary = UpdateSummary::new(true);
        let result = OrchestratorResult {
            summary,
            write_results: Vec::new(),
            errors: Vec::new(),
        };
        let mut output = Vec::new();

        formatter.format(&result, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&output_str).unwrap();
        assert_eq!(parsed["dry_run"], true);
    }

    #[test]
    fn test_format_json_with_errors() {
        // エラーが含まれる場合の出力確認
        use crate::orchestrator::OrchestratorError;
        let formatter = JsonFormatter::new(Verbosity::Normal);
        let summary = UpdateSummary::new(false);
        let result = OrchestratorResult {
            summary,
            write_results: Vec::new(),
            errors: vec![OrchestratorError::RegistryError {
                package: "serde".into(),
                message: "fetch failed: timeout".into(),
            }],
        };
        let mut output = Vec::new();

        formatter.format(&result, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&output_str).unwrap();
        let errors = parsed["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].as_str().unwrap().contains("fetch failed"));
    }

    #[test]
    fn test_skip_reason_to_string_all_variants() {
        // 全SkipReason変換の確認
        assert_eq!(
            JsonFormatter::skip_reason_to_string(&SkipReason::NotInOnlyList),
            "not_in_only_list"
        );
        assert_eq!(
            JsonFormatter::skip_reason_to_string(&SkipReason::FetchFailed("timeout".into())),
            "fetch_failed: timeout"
        );
        assert_eq!(
            JsonFormatter::skip_reason_to_string(&SkipReason::LanguageFiltered),
            "language_filtered"
        );
        assert_eq!(
            JsonFormatter::skip_reason_to_string(&SkipReason::NoSuitableVersion),
            "no_suitable_version"
        );
        assert_eq!(
            JsonFormatter::skip_reason_to_string(&SkipReason::ParseError("invalid".into())),
            "parse_error: invalid"
        );
    }

    #[test]
    fn test_git_update_source_redacts_embedded_credentials() {
        let dependency =
            sample_dependency("private-crate", "1.0.0").with_git_source(GitSource::new(
                "https://user:secret-token@example.com/org/repo.git",
                GitReference::Tag("v1.0.0".to_string()),
            ));
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("Cargo.toml"), Language::Rust);
        manifest.add_result(UpdateResult::update(dependency, "v1.1.0"));

        let output = JsonFormatter::new(Verbosity::Normal).manifest_to_json(&manifest);

        assert_eq!(
            serde_json::to_value(output).unwrap()["updates"][0]["source"].as_str(),
            Some("https://***@example.com/org/repo.git")
        );
    }

    /// Issue #148: `--refresh-lock` の結果のディレクトリと install・事前検査のエラーに入る
    /// パスは正規化されていて、Windows では `\\?\` が付く。JSON・テキスト・diff のどれにも
    /// 外して出す。
    #[test]
    fn canonical_lock_refresh_and_error_paths_are_shown_without_the_verbatim_prefix() {
        use crate::orchestrator::OrchestratorError;
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let shown = crate::user_path::for_display(&directory)
            .display()
            .to_string();
        let mut summary = UpdateSummary::new(false);
        summary
            .lock_refreshes
            .push(crate::domain::LockRefreshResult {
                directory: directory.clone(),
                language: Some(Language::Rust),
                status: "failed".into(),
                changed: false,
                error: Some("lock refresh failed".into()),
            });
        let errors = vec![
            OrchestratorError::InstallResolutionError {
                directory: directory.clone(),
                message: "target was not locked".into(),
            },
            OrchestratorError::NodePreflightError {
                directory: directory.clone(),
                message: "the existing pnpm-lock.yaml is stale".into(),
            },
            OrchestratorError::CargoPreflightError {
                manifest: directory.join("Cargo.toml"),
                root: None,
                message: "workspace root unknown".into(),
            },
        ];
        for error in &errors {
            let message = error.to_string();
            assert!(message.contains(&shown), "{message}");
            assert!(!message.contains(r"\\?\"), "{message}");
        }
        let result = OrchestratorResult {
            summary,
            write_results: Vec::new(),
            errors,
        };

        let mut output = Vec::new();
        JsonFormatter::new(Verbosity::Normal)
            .format(&result, &mut output)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(parsed["lock_refreshes"][0]["directory"], shown.as_str());
        for error in parsed["errors"].as_array().unwrap() {
            assert!(!error.as_str().unwrap().contains(r"\\?\"), "{error}");
        }

        for output in [
            {
                let mut text = Vec::new();
                crate::output::TextFormatter::with_color(Verbosity::Normal, false, false)
                    .format(&result, &mut text)
                    .unwrap();
                String::from_utf8(text).unwrap()
            },
            {
                let mut diff = Vec::new();
                crate::output::DiffFormatter::new(false)
                    .format(&result, &mut diff)
                    .unwrap();
                String::from_utf8(diff).unwrap()
            },
        ] {
            assert!(!output.contains(r"\\?\"), "{output}");
            assert!(
                output.contains(&format!("Lock refresh {shown} (")),
                "{output}"
            );
        }
    }

    #[test]
    fn test_format_json_empty_result() {
        // 更新もスキップもない空の結果
        let formatter = JsonFormatter::new(Verbosity::Normal);
        let summary = UpdateSummary::new(false);
        let result = OrchestratorResult {
            summary,
            write_results: Vec::new(),
            errors: Vec::new(),
        };
        let mut output = Vec::new();

        formatter.format(&result, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&output_str).unwrap();
        assert_eq!(parsed["summary"]["updates"], 0);
        assert_eq!(parsed["summary"]["failed"], 0);
        assert_eq!(parsed["summary"]["skips"], 0);
        assert!(parsed["manifests"].as_array().unwrap().is_empty());
        // エラーがない場合はerrorsフィールドが省略される
        assert!(parsed.get("errors").is_none() || parsed["errors"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_format_json_separates_write_failures() {
        // 回帰 (#21): 書き込めなかった更新は `updates` と `summary.updates` に入れず、
        // `failed` に理由付きで入れる。`summary` の件数は各配列の長さの和と一致する
        let mut result = create_test_result();
        let manifest = &mut result.summary.manifests[0];
        manifest.add_result(UpdateResult::update(
            sample_dependency("react", "18.0.0"),
            "19.0.0",
        ));
        manifest.record_write_error(2, "Failed to update react: package not found");

        for verbosity in [Verbosity::Normal, Verbosity::Verbose] {
            let mut output = Vec::new();
            JsonFormatter::new(verbosity)
                .format(&result, &mut output)
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_slice(&output).unwrap();

            assert_eq!(parsed["summary"]["updates"], 1);
            assert_eq!(parsed["summary"]["failed"], 1);
            assert_eq!(parsed["summary"]["skips"], 1);
            let manifest = &parsed["manifests"][0];
            let updates = manifest["updates"].as_array().unwrap();
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0]["name"], "lodash");
            assert!(updates[0].get("error").is_none());
            let failed = manifest["failed"].as_array().unwrap();
            assert_eq!(failed.len(), 1);
            assert_eq!(failed[0]["name"], "react");
            assert_eq!(failed[0]["from"], "18.0.0");
            assert_eq!(failed[0]["to"], "19.0.0");
            assert_eq!(
                failed[0]["error"],
                "Failed to update react: package not found"
            );
            if verbosity == Verbosity::Verbose {
                assert_eq!(parsed["summary"]["by_language"][0]["updates"], 1);
                assert_eq!(parsed["summary"]["by_language"][0]["failed"], 1);
            }
        }

        let mut output = Vec::new();
        JsonFormatter::new(Verbosity::Normal)
            .format_summary(&result.summary, &mut output)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(parsed["updates"], 1);
        assert_eq!(parsed["failed"], 1);
    }

    #[test]
    fn test_format_json_always_lists_failed() {
        // 書き込めなかった更新が無くても `failed` は空の配列で出す
        let mut output = Vec::new();
        JsonFormatter::new(Verbosity::Normal)
            .format(&create_test_result(), &mut output)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(parsed["summary"]["failed"], 0);
        assert!(
            parsed["manifests"][0]["failed"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}
