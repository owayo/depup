//! 人間が読みやすいテキスト出力フォーマッタ
//!
//! このモジュールが提供するもの:
//! - カラー付き更新結果の表示
//! - セマンティックバージョン変更種別の表示 (major/minor/patch)
//! - 本番/開発依存関係のグループ分け
//! - スキップされたパッケージの理由表示
//! - 詳細な内訳付きサマリ

#[cfg(test)]
use crate::domain::Language;
use crate::domain::{
    ChangeLevel, GitReference, GitSource, ManifestUpdateResult, SkipReason, UpdateResult,
    UpdateSummary,
};
use crate::orchestrator::OrchestratorResult;
use crate::output::{OutputFormatter, Verbosity};
use crate::update::numeric_core;
use chrono::{DateTime, Utc};
use colored::Colorize;
use std::io::Write;

/// セマンティックバージョン変更種別
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionChangeType {
    /// メジャーバージョン変更 (破壊的)
    Major,
    /// マイナーバージョン変更 (機能追加)
    Minor,
    /// パッチバージョン変更 (修正)
    Patch,
    /// 新規バージョン追加 (以前のバージョンなし)
    New,
    /// 不明またはパース不可
    Unknown,
}

impl VersionChangeType {
    /// 2つのバージョン間の変更種別を判定
    ///
    /// major/minor/patch の分類は `--max-change` の judge が使う
    /// `ChangeLevel::from_versions` (任意桁の数値コア比較) に委譲し、
    /// 表示ラベルと judge の分類が食い違わないようにする。
    pub fn from_versions(old: &str, new: &str) -> Self {
        // 旧バージョンが空か "-" なら新規追加
        if old.is_empty() || old == "-" {
            return VersionChangeType::New;
        }

        match ChangeLevel::from_versions(old, new) {
            Some(ChangeLevel::Major) => VersionChangeType::Major,
            Some(ChangeLevel::Minor) => VersionChangeType::Minor,
            Some(ChangeLevel::Patch) => VersionChangeType::Patch,
            // ChangeLevel は「数値コア同値」と「パース不能」の両方で None を返す。
            // 数値コアが両側で取れているなら先頭3セグメント同値 (旧実装と同じく
            // Patch 表示)、取れていなければ Unknown。
            None => {
                if numeric_core(old.trim()).is_empty() || numeric_core(new.trim()).is_empty() {
                    VersionChangeType::Unknown
                } else {
                    VersionChangeType::Patch
                }
            }
        }
    }

    /// カラー付き表示ラベルを取得
    pub fn colored_label(&self) -> String {
        match self {
            VersionChangeType::Major => "major".red().bold().to_string(),
            VersionChangeType::Minor => "minor".yellow().to_string(),
            VersionChangeType::Patch => "patch".green().to_string(),
            VersionChangeType::New => "new".cyan().to_string(),
            VersionChangeType::Unknown => "?".dimmed().to_string(),
        }
    }

    /// プレーンラベルを取得
    pub fn label(&self) -> &'static str {
        match self {
            VersionChangeType::Major => "major",
            VersionChangeType::Minor => "minor",
            VersionChangeType::Patch => "patch",
            VersionChangeType::New => "new",
            VersionChangeType::Unknown => "?",
        }
    }
}

/// verbose モードでのスキップ表示用パッケージ情報
struct SkipPackageInfo {
    name: String,
    version: String,
    released_at: Option<DateTime<Utc>>,
}

/// 同一マニフェスト内の共通エラー。番号は表示順に決める。
struct FailureGroup<'a> {
    reason: &'a str,
    count: usize,
    shown: usize,
}

impl<'a> FailureGroup<'a> {
    fn repeated(updates: &[&'a UpdateResult]) -> Vec<Self> {
        let mut groups: Vec<Self> = Vec::new();
        for reason in updates
            .iter()
            .filter(|result| result.cancellation().is_none())
            .filter_map(|result| result.write_error())
        {
            if let Some(group) = groups.iter_mut().find(|group| group.reason == reason) {
                group.count += 1;
            } else {
                groups.push(Self {
                    reason,
                    count: 1,
                    shown: 0,
                });
            }
        }
        groups.retain(|group| group.count > 1);
        groups
    }
}

/// 条件付きスタイリング用の名前付きカラー
#[derive(Clone, Copy)]
enum Color {
    Red,
    Green,
    Yellow,
    Cyan,
    Dimmed,
}

/// 人間が読みやすい出力用テキストフォーマッタ
pub struct TextFormatter {
    /// 詳細度レベル
    verbosity: Verbosity,
    /// dry-run かどうか
    dry_run: bool,
    /// カラー表示を使用するか
    color: bool,
}

impl TextFormatter {
    /// 新しいテキストフォーマッタを作成
    pub fn new(verbosity: Verbosity, dry_run: bool) -> Self {
        Self {
            verbosity,
            dry_run,
            color: true,
        }
    }

    /// カラーオプション付きで新しいテキストフォーマッタを作成
    pub fn with_color(verbosity: Verbosity, dry_run: bool, color: bool) -> Self {
        Self {
            verbosity,
            dry_run,
            color,
        }
    }

    /// 該当する場合 dry-run プレフィックスを取得
    fn dry_run_prefix(&self) -> String {
        if self.dry_run {
            if self.color {
                format!("{} ", "(dry-run)".cyan())
            } else {
                "(dry-run) ".to_string()
            }
        } else {
            String::new()
        }
    }

    /// スキップ理由を表示用にフォーマット
    fn format_skip_reason(&self, reason: &SkipReason) -> String {
        match reason {
            SkipReason::Pinned => "pinned".to_string(),
            SkipReason::AlreadyLatest => "latest".to_string(),
            SkipReason::CurrentVersionTooRecent => "newer than --age".to_string(),
            SkipReason::Excluded => "excluded".to_string(),
            SkipReason::NotInOnlyList => "not in --only".to_string(),
            SkipReason::PnpmOverride(message) => message.clone(),
            SkipReason::GradleWrapperChecksum | SkipReason::NuGetLegacy => reason.to_string(),
            SkipReason::NonPublicSource(origin) => format!("non-public source ({origin})"),
            SkipReason::SourceUnverified(reason) => {
                format!("source could not be verified ({reason})")
            }
            SkipReason::FetchFailed(msg) => format!("fetch failed: {}", msg),
            SkipReason::LanguageFiltered => "filtered".to_string(),
            SkipReason::NoSuitableVersion => "no suitable version".to_string(),
            SkipReason::KnownVulnerabilities(_) => {
                "no eligible update without known vulnerabilities".to_string()
            }
            SkipReason::ReleaseDateUnknown(version) => {
                format!("release date unavailable for {version}")
            }
            SkipReason::ReleaseDateUnchecked(version) => {
                format!("release date lookup limit reached; {version} and older not checked")
            }
            SkipReason::ParseError(msg) => format!("parse error: {}", msg),
            SkipReason::ChangeLevelLimited(level) => format!("max-change={}", level),
            SkipReason::TauriSync(series) => format!("held at {series} for Tauri sync"),
            // 宣言ごとの要求は write_cargo_requirement_diagnostics が出す。ここは集計の見出し
            SkipReason::CargoRequirement(_) => "held by Cargo requirements".to_string(),
        }
    }

    /// 整列のためにパッケージ名の最大長を計算
    fn max_name_length(&self, results: &[&UpdateResult]) -> usize {
        results
            .iter()
            .map(|r| match r {
                UpdateResult::Update { dependency, .. } => dependency.name.len(),
                UpdateResult::Skip { dependency, .. } => dependency.name.len(),
            })
            .max()
            .unwrap_or(0)
    }

    /// 失敗理由を更新行の末尾に付ける。複数行のエラーも1行に収める。
    fn write_failed_marker(&self, write_error: Option<&str>, canceled: bool) -> String {
        let Some(reason) = write_error else {
            return String::new();
        };
        let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
        let status = if canceled { "canceled" } else { "failed" };
        if self.color {
            format!(" {}", format!("✗ {status}: {reason}").red())
        } else {
            format!(" [{status}: {reason}]")
        }
    }

    /// 単一の更新行をフォーマット
    #[allow(clippy::too_many_arguments)]
    fn format_update_line(
        &self,
        name: &str,
        old_version: &str,
        new_version: &str,
        is_dev: bool,
        released_at: Option<DateTime<Utc>>,
        variable_name: Option<&str>,
        osv_skipped: &[String],
        osv_checked: bool,
        write_error: Option<&str>,
        canceled: bool,
        max_name_len: usize,
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        let change_type = VersionChangeType::from_versions(old_version, new_version);
        let dev_marker = if is_dev { " 🔧" } else { "" };
        let failed_marker = self.write_failed_marker(write_error, canceled);

        // リリース日をフォーマット
        let date_display = released_at
            .map(|d| format!(" ({})", d.format("%Y/%m/%d %H:%M")))
            .unwrap_or_else(|| " (release date unknown)".to_string());

        // 変数インジケータをフォーマット
        let var_display = variable_name
            .map(|v| format!(" via ${}", v))
            .unwrap_or_default();

        // OSV インジケータ (採用版が OSV を通過した場合のみ)
        let osv_marker_plain = if osv_checked { " [osv-ok]" } else { "" };

        if self.color {
            let name_display = format!("{:width$}", name, width = max_name_len);
            let arrow = "→".dimmed();
            let change_label = change_type.colored_label();
            let dev_display = if is_dev {
                " 🔧".dimmed().to_string()
            } else {
                String::new()
            };
            let date_colored = released_at
                .map(|d| {
                    format!(" ({})", d.format("%Y/%m/%d %H:%M"))
                        .dimmed()
                        .to_string()
                })
                .unwrap_or_else(|| " (release date unknown)".dimmed().to_string());
            let var_colored = variable_name
                .map(|v| format!(" via ${}", v).cyan().to_string())
                .unwrap_or_default();
            let osv_colored = if osv_checked {
                " ✓ OSV".green().to_string()
            } else {
                String::new()
            };

            writeln!(
                writer,
                "  {} {} {} {} [{}]{}{}{}{}{}",
                name_display,
                old_version.dimmed(),
                arrow,
                new_version.bright_white().bold(),
                change_label,
                date_colored,
                var_colored,
                osv_colored,
                dev_display,
                failed_marker
            )?;
        } else {
            writeln!(
                writer,
                "  {:width$} {} -> {} [{}]{}{}{}{}{}",
                name,
                old_version,
                new_version,
                change_type.label(),
                date_display,
                var_display,
                osv_marker_plain,
                dev_marker,
                failed_marker,
                width = max_name_len
            )?;
        }

        // OSV で除外された候補があれば 1 行追記
        if !osv_skipped.is_empty() {
            let indent = " ".repeat(max_name_len + 4);
            let body = if self.verbosity == Verbosity::Verbose {
                format!("↳ OSV skipped: {}", osv_skipped.join(", "))
            } else {
                format!(
                    "↳ OSV: {} candidate(s) excluded; details: --verbose",
                    osv_skipped.len()
                )
            };
            if self.color {
                writeln!(writer, "{}{}", indent, body.yellow())?;
            } else {
                writeln!(writer, "{}{}", indent, body)?;
            }
        }
        Ok(())
    }

    /// git 依存の更新行をフォーマットする
    /// 例: `  tree-sitter-xojo  branch=main  f41817b3 → 045c52a6  [git]`
    #[allow(clippy::too_many_arguments)]
    fn format_git_update_line(
        &self,
        name: &str,
        git: &GitSource,
        new_version: &str,
        is_dev: bool,
        write_error: Option<&str>,
        canceled: bool,
        max_name_len: usize,
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        let failed_marker = self.write_failed_marker(write_error, canceled);
        let ref_label = git.reference.display_name();
        let (old_display, new_display) = match &git.reference {
            GitReference::Tag(current) => (current.clone(), new_version.to_string()),
            _ => {
                let old_short = git
                    .short_current_commit()
                    .unwrap_or_else(|| "-".to_string());
                let new_short: String = new_version.chars().take(8).collect();
                (old_short, new_short)
            }
        };
        let dev_marker = if is_dev { " 🔧" } else { "" };
        if self.color {
            let name_display = format!("{:width$}", name, width = max_name_len);
            writeln!(
                writer,
                "  {} {} {} {} {} {}{}{}",
                name_display,
                ref_label.cyan(),
                old_display.dimmed(),
                "→".dimmed(),
                new_display.bright_white().bold(),
                "[git]".dimmed(),
                dev_marker.dimmed(),
                failed_marker
            )
        } else {
            writeln!(
                writer,
                "  {:width$} {} {} -> {} [git]{}{}",
                name,
                ref_label,
                old_display,
                new_display,
                dev_marker,
                failed_marker,
                width = max_name_len
            )
        }
    }

    /// 更新グループ (本番/開発) の各更新行を書き出す
    fn write_update_group(
        &self,
        updates: &[&UpdateResult],
        is_dev: bool,
        max_name_len: usize,
        failures: &mut [FailureGroup<'_>],
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        for result in updates {
            if let UpdateResult::Update {
                dependency,
                new_version,
                released_at,
                osv_skipped,
                osv_checked,
                osv_risk_tradeoff,
                age_exemption,
                write_error,
                cargo_requirement,
                ..
            } = result
            {
                let cancellation = result.cancellation();
                let mut display_error = write_error.clone();
                let show_line = if cancellation.is_some() && self.verbosity == Verbosity::Normal {
                    false
                } else if let Some((index, group)) = failures
                    .iter_mut()
                    .enumerate()
                    .find(|(_, group)| Some(group.reason) == write_error.as_deref())
                {
                    display_error = Some(format!("#{}", index + 1));
                    // 個別の診断が付く行は省略せず、対象名と版を残す。
                    let show = group.shown < 3
                        || !osv_skipped.is_empty()
                        || osv_risk_tradeoff.is_some()
                        || age_exemption.is_some()
                        || cargo_requirement.is_some();
                    group.shown += usize::from(show);
                    show
                } else {
                    true
                };
                if show_line {
                    // git 依存は専用フォーマットで表示
                    if let Some(git) = &dependency.git_source {
                        self.format_git_update_line(
                            &dependency.name,
                            git,
                            new_version,
                            is_dev,
                            display_error.as_deref(),
                            cancellation.is_some(),
                            max_name_len,
                            writer,
                        )?;
                    } else {
                        // バージョンなしの依存には "-" を表示。
                        // 更新先はレジストリが返す生の値なので、現在版も同じ書式
                        // (Go なら `v` 付き) に揃える
                        let current_version = dependency.version_spec.display_version();
                        let old_version = if current_version.is_empty() {
                            "-"
                        } else {
                            &current_version
                        };
                        self.format_update_line(
                            &dependency.name,
                            old_version,
                            new_version,
                            is_dev,
                            *released_at,
                            dependency.variable_name.as_deref(),
                            osv_skipped,
                            *osv_checked,
                            display_error.as_deref(),
                            cancellation.is_some(),
                            max_name_len,
                            writer,
                        )?;
                    }
                    if let Some(conflict) = cargo_requirement {
                        self.write_wrapped_colored(
                            writer,
                            &" ".repeat(max_name_len + 4),
                            &format!("↳ Cargo requirements exclude {conflict}"),
                            Color::Yellow,
                        )?;
                    }
                }
                if let Some(exemption) = age_exemption
                    && (cancellation.is_none() || self.verbosity == Verbosity::Verbose)
                {
                    writeln!(
                        writer,
                        "    age exempt: {} ({})",
                        exemption.identity, exemption.evidence
                    )?;
                }
                if let Some(reduction) = osv_risk_tradeoff {
                    if self.verbosity == Verbosity::Verbose {
                        writeln!(writer, "    ⚠ {}", reduction.describe(&dependency.name))?;
                    } else {
                        let status = match cancellation {
                            Some(state) if state.recovered => "candidate not applied",
                            Some(_) => "recovery incomplete; installed version unverified",
                            None if write_error.is_some() => {
                                "update failed; installed version unverified"
                            }
                            None if self.dry_run => "dry-run candidate",
                            None => "selected candidate",
                        };
                        let assessment = if cancellation.is_some() || write_error.is_some() {
                            "OSV candidate trade-off"
                        } else {
                            "OSV severity trade-off accepted"
                        };
                        crate::output::write_wrapped(
                            writer,
                            if show_line { "    ⚠ " } else { "  ⚠ " },
                            &format!(
                                "{} {} -> {}: {status}; {assessment} (fixed: {}, introduced: {}, retained: {}); known vulnerabilities remain; details: --verbose",
                                dependency.name,
                                reduction.baseline_versions.join(", "),
                                reduction.candidate_versions.join(", "),
                                reduction.fixed.len(),
                                reduction.introduced.len(),
                                reduction.retained.len()
                            ),
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// グループ化した更新でマニフェストをフォーマット
    fn format_manifest_grouped(
        &self,
        manifest: &ManifestUpdateResult,
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        let prefix = self.dry_run_prefix();

        // 更新とスキップを収集。行には書き込めなかった更新も印を付けて並べる
        let updates: Vec<_> = manifest.judged_updates().collect();
        let skips: Vec<_> = manifest.skips().collect();

        // 更新もスキップもない完全に空のマニフェストを除外
        if updates.is_empty() && skips.is_empty() {
            return Ok(());
        }

        // 更新数とスキップ数をカウント。更新数には書き込めなかった更新を含めず、別に数える
        let update_count = manifest.update_count();
        let canceled_count = manifest
            .results
            .iter()
            .filter(|result| result.cancellation().is_some())
            .count();
        let failed_count = manifest.failed_count() - canceled_count;
        let skip_count = skips.len();

        // 更新なしでスキップありの場合、スキップサマリを表示 (非 verbose モードでも)
        if updates.is_empty() && !skips.is_empty() {
            let path_display = manifest.path.display().to_string();
            let lang_display = format!("({})", manifest.language);
            // 更新ありの見出しと同じく `(dry-run)` 接頭辞を付ける。
            // ここだけ落とすと、両方が混在するプロジェクトで一部の行にしか付かない
            writeln!(
                writer,
                "{}{} {} — {} updates, {} {}",
                prefix,
                self.maybe_bold(&path_display),
                self.maybe_dimmed(&lang_display),
                self.maybe_dimmed("0"),
                self.apply_color(&skip_count.to_string(), Color::Yellow),
                if skip_count == 1 { "skip" } else { "skips" }
            )?;

            // スキップ理由のサマリを表示
            let skip_reasons = self.summarize_skip_reasons(&skips);
            self.write_skip_reasons(&skip_reasons, self.verbosity == Verbosity::Verbose, writer)?;
            self.write_osv_diagnostics(&skips, writer)?;
            self.write_cargo_requirement_diagnostics(&skips, writer)?;
            self.write_git_age_diagnostics(&skips, writer)?;
            writeln!(writer)?;
            return Ok(());
        }

        // 本番依存と開発依存を分離
        let (prod_updates, dev_updates): (Vec<&UpdateResult>, Vec<&UpdateResult>) =
            updates.into_iter().partition(|r| {
                if let UpdateResult::Update { dependency, .. } = r {
                    !dependency.is_dev
                } else {
                    true
                }
            });

        // カウント付きマニフェストヘッダを書き出す。書き込めなかった更新があるときだけ
        // その件数も出す
        let path_display = manifest.path.display().to_string();
        let lang_display = format!("({})", manifest.language);
        let mut failed_display = if failed_count > 0 {
            format!(
                ", {} failed",
                self.apply_color(&failed_count.to_string(), Color::Red)
            )
        } else {
            String::new()
        };
        if canceled_count > 0 {
            failed_display.push_str(&format!(
                ", {} canceled",
                self.apply_color(&canceled_count.to_string(), Color::Yellow)
            ));
        }
        writeln!(
            writer,
            "{}{} {} — {} {}{}, {} {}",
            prefix,
            self.maybe_bold(&path_display),
            self.maybe_dimmed(&lang_display),
            self.apply_color(&update_count.to_string(), Color::Green),
            if update_count == 1 {
                "update"
            } else {
                "updates"
            },
            failed_display,
            self.maybe_dimmed(&skip_count.to_string()),
            if skip_count == 1 { "skip" } else { "skips" }
        )?;

        // 整列のために名前の最大長を取得 (分割済みベクタを使用)
        let all_results: Vec<&UpdateResult> = prod_updates
            .iter()
            .chain(dev_updates.iter())
            .copied()
            .collect();
        let max_name_len = self.max_name_length(&all_results).max(20);

        let mut failures = if self.verbosity == Verbosity::Normal {
            FailureGroup::repeated(&all_results)
        } else {
            Vec::new()
        };
        for (index, group) in failures.iter().enumerate() {
            writeln!(
                writer,
                "  {}",
                self.apply_color(
                    &format!("Failure #{} ({} packages):", index + 1, group.count),
                    Color::Red,
                )
            )?;
            crate::output::write_wrapped(writer, "    ", group.reason)?;
        }

        if canceled_count > 0 && self.verbosity == Verbosity::Normal {
            writeln!(
                writer,
                "  Canceled updates: see recovery report above; use --verbose for packages and reasons."
            )?;
        }

        // 本番依存を書き出す
        if !prod_updates.is_empty() {
            self.write_update_group(&prod_updates, false, max_name_len, &mut failures, writer)?;
        }

        // 開発依存を書き出す
        if !dev_updates.is_empty() {
            self.write_update_group(&dev_updates, true, max_name_len, &mut failures, writer)?;
        }

        for (index, group) in failures.iter().enumerate() {
            if group.count > group.shown {
                writeln!(
                    writer,
                    "  ... {} more failed updates (#{}); use --verbose to list all packages",
                    group.count - group.shown,
                    index + 1
                )?;
            }
        }

        // verbose モードでスキップを書き出す
        if self.verbosity == Verbosity::Verbose && !skips.is_empty() {
            writeln!(writer)?;
            let skip_reasons = self.summarize_skip_reasons(&skips);
            self.write_skip_reasons(&skip_reasons, true, writer)?;
        }

        self.write_osv_diagnostics(&skips, writer)?;
        self.write_cargo_requirement_diagnostics(&skips, writer)?;
        self.write_git_age_diagnostics(&skips, writer)?;

        writeln!(writer)?;
        Ok(())
    }

    fn write_git_age_diagnostics(
        &self,
        skips: &[&UpdateResult],
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        for result in skips.iter().filter(|r| r.git_age_notice()) {
            if let UpdateResult::Skip {
                dependency,
                reason,
                age_exemption,
                ..
            } = result
                && let Some(git) = &dependency.git_source
            {
                write!(
                    writer,
                    "  {} {} [git] {reason}",
                    dependency.name, git.reference
                )?;
                if let Some(evidence) = age_exemption {
                    write!(
                        writer,
                        " (age exempt: {}, {})",
                        evidence.identity, evidence.evidence
                    )?;
                }
                writeln!(writer)?;
            }
        }
        Ok(())
    }

    /// Cargo の直接依存の要求で据え置いた宣言は、通常表示でも据え置いた版と要求を示す (#236)。
    fn write_cargo_requirement_diagnostics(
        &self,
        skips: &[&UpdateResult],
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        for result in skips {
            let UpdateResult::Skip {
                dependency,
                reason: SkipReason::CargoRequirement(conflict),
                ..
            } = result
            else {
                continue;
            };
            crate::output::write_wrapped(
                writer,
                "  ",
                &format!(
                    "{} remains at {}: Cargo requirements exclude {conflict}",
                    dependency.name,
                    dependency.version_spec.display_version(),
                ),
            )?;
        }
        Ok(())
    }

    /// OSV によって更新できなかった依存は、通常表示でも保持した版と理由を示す。
    fn write_osv_diagnostics(
        &self,
        skips: &[&UpdateResult],
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        for result in skips {
            let UpdateResult::Skip {
                dependency,
                reason: SkipReason::KnownVulnerabilities(diagnostic),
                ..
            } = result
            else {
                continue;
            };
            writeln!(
                writer,
                "  {} manifest baseline remains at {}: OSV excluded {}",
                dependency.name,
                dependency.version_spec.display_version(),
                if self.verbosity == Verbosity::Verbose {
                    diagnostic.skipped_versions.join(", ")
                } else {
                    let newest = diagnostic
                        .skipped_versions
                        .first()
                        .and_then(|v| v.split_whitespace().next())
                        .unwrap_or("unknown");
                    format!(
                        "{} candidate versions, newest {newest}",
                        diagnostic.skipped_versions.len()
                    )
                }
            )?;
            if diagnostic.current_vulnerable {
                let ids = if diagnostic.current_advisories.is_empty() {
                    "no advisory IDs".to_string()
                } else {
                    if self.verbosity == Verbosity::Verbose {
                        diagnostic.current_advisories.join(", ")
                    } else {
                        format!("{} advisories", diagnostic.current_advisories.len())
                    }
                };
                writeln!(
                    writer,
                    "    current version has known vulnerabilities ({ids})"
                )?;
            }
            if let Some(error) = &diagnostic.current_check_error {
                writeln!(writer, "    current version OSV check failed: {error}")?;
            }
            if let Some(waiting) = &diagnostic.safe_after_age {
                writeln!(
                    writer,
                    "    {} has no known vulnerabilities; satisfies --age at {}",
                    waiting.version,
                    waiting.eligible_at.to_rfc3339()
                )?;
            }
            if let Some(error) = &diagnostic.waiting_check_error {
                writeln!(
                    writer,
                    "    OSV check for versions waiting for --age incomplete: {error}"
                )?;
            }
        }
        Ok(())
    }

    /// 変更種別ごとに更新数をカウント
    fn count_by_change_type(&self, summary: &UpdateSummary) -> (usize, usize, usize, usize, usize) {
        let mut major = 0;
        let mut minor = 0;
        let mut patch = 0;
        let mut new = 0;
        let mut unknown = 0;

        for manifest in &summary.manifests {
            for result in manifest.updates() {
                if let UpdateResult::Update {
                    dependency,
                    new_version,
                    ..
                } = result
                {
                    match VersionChangeType::from_versions(
                        &dependency.version_spec.version,
                        new_version,
                    ) {
                        VersionChangeType::Major => major += 1,
                        VersionChangeType::Minor => minor += 1,
                        VersionChangeType::Patch => patch += 1,
                        VersionChangeType::New => new += 1,
                        VersionChangeType::Unknown => unknown += 1,
                    }
                }
            }
        }

        (major, minor, patch, new, unknown)
    }

    /// 理由ごとにスキップ数をカウント
    fn count_by_skip_reason(&self, summary: &UpdateSummary) -> Vec<(String, usize)> {
        use std::collections::HashMap;
        let mut counts: HashMap<String, usize> = HashMap::new();

        for manifest in &summary.manifests {
            for result in manifest.skips() {
                if let UpdateResult::Skip { reason, .. } = result {
                    let key = self.format_skip_reason(reason);
                    *counts.entry(key).or_insert(0) += 1;
                }
            }
        }

        let mut result: Vec<_> = counts.into_iter().collect();
        // カウント降順。同数のときは HashMap のイテレーション順が実行ごとに変わる
        // (RandomState のシードがインスタンスごとに違う) ので、理由名を第 2 キーにして
        // 出力順を確定させる。CI のスナップショット比較で偽の差分が出るのを防ぐ
        result.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        result
    }

    /// カラー有効時にボールドスタイルを適用
    fn maybe_bold(&self, text: &str) -> String {
        if self.color {
            text.bold().to_string()
        } else {
            text.to_string()
        }
    }

    /// カラー有効時に暗いスタイルを適用
    fn maybe_dimmed(&self, text: &str) -> String {
        if self.color {
            text.dimmed().to_string()
        } else {
            text.to_string()
        }
    }

    /// `text` を [`crate::output::write_wrapped`] と同じく 100 桁で折り返し、各行の本文に
    /// `color` を付けて書く (色の制御文字を桁数に数えない)
    fn write_wrapped_colored(
        &self,
        writer: &mut dyn Write,
        prefix: &str,
        text: &str,
        color: Color,
    ) -> std::io::Result<()> {
        let mut plain = Vec::new();
        crate::output::write_wrapped(&mut plain, prefix, text)?;
        for line in String::from_utf8_lossy(&plain).lines() {
            let body = line.trim_start();
            let indent = &line[..line.len() - body.len()];
            writeln!(writer, "{indent}{}", self.apply_color(body, color))?;
        }
        Ok(())
    }

    /// カラー有効時にテキストに名前付きカラーを適用
    fn apply_color(&self, text: &str, color: Color) -> String {
        if self.color {
            match color {
                Color::Red => text.red().to_string(),
                Color::Green => text.green().to_string(),
                Color::Yellow => text.yellow().to_string(),
                Color::Cyan => text.cyan().to_string(),
                Color::Dimmed => text.dimmed().to_string(),
            }
        } else {
            text.to_string()
        }
    }

    /// スキップ理由行を書き出す (verbose: パッケージ詳細付き、normal: カウントのみ)
    fn write_skip_reasons(
        &self,
        skip_reasons: &[(String, usize, Vec<SkipPackageInfo>)],
        verbose: bool,
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        for (reason, count, packages) in skip_reasons {
            if verbose {
                writeln!(
                    writer,
                    "  {} {}:",
                    self.apply_color(&count.to_string(), Color::Yellow),
                    self.maybe_dimmed(reason),
                )?;
                let max_name = packages
                    .iter()
                    .map(|p| p.name.len())
                    .max()
                    .unwrap_or(0)
                    .max(20);
                for pkg in packages {
                    let date_str = pkg
                        .released_at
                        .map(|d| format!("  ({})", d.format("%Y/%m/%d %H:%M")))
                        .unwrap_or_default();
                    // ANSI エスケープを含む文字列に {:width$} を使うと可視幅が
                    // ずれるため、先にパディングしてから着色する
                    let padded_name = format!("{:width$}", pkg.name, width = max_name);
                    writeln!(
                        writer,
                        "    {} {}{}",
                        self.maybe_dimmed(&padded_name),
                        self.maybe_dimmed(&pkg.version),
                        self.maybe_dimmed(&date_str),
                    )?;
                }
            } else {
                writeln!(
                    writer,
                    "  {} {}",
                    self.apply_color(&count.to_string(), Color::Yellow),
                    self.maybe_dimmed(reason)
                )?;
            }
        }
        Ok(())
    }

    /// スキップ結果のリストからスキップ理由をサマリ化
    /// 戻り値: Vec<(理由文字列, カウント, パッケージ情報)>
    fn summarize_skip_reasons(
        &self,
        skips: &[&UpdateResult],
    ) -> Vec<(String, usize, Vec<SkipPackageInfo>)> {
        use std::collections::HashMap;
        let mut groups: HashMap<String, Vec<SkipPackageInfo>> = HashMap::new();

        for result in skips {
            if let UpdateResult::Skip {
                dependency,
                reason,
                released_at,
                ..
            } = result
            {
                let key = self.format_skip_reason(reason);
                groups.entry(key).or_default().push(SkipPackageInfo {
                    name: dependency.name.clone(),
                    // 更新行の表示と書式を揃える (Go なら `v` 付き)
                    version: dependency.version_spec.display_version(),
                    released_at: *released_at,
                });
            }
        }

        let mut result: Vec<_> = groups
            .into_iter()
            .map(|(reason, packages)| {
                let count = packages.len();
                (reason, count, packages)
            })
            .collect();
        // カウント降順。同数のときは理由名で確定させる (count_by_skip_reason と同方針)
        result.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        result
    }
}

impl OutputFormatter for TextFormatter {
    fn format(&self, result: &OrchestratorResult, writer: &mut dyn Write) -> std::io::Result<()> {
        for refresh in &result.summary.lock_refreshes {
            writeln!(
                writer,
                "Lock refresh {} ({}): {}{}{}",
                crate::user_path::display(&refresh.directory),
                refresh
                    .language
                    .map_or("no eligible scope", |language| language.display_name()),
                refresh.status,
                if refresh.changed {
                    " (lockfile changed)"
                } else {
                    ""
                },
                refresh
                    .error
                    .as_ref()
                    .map_or(String::new(), |error| format!(" — {error}"))
            )?;
        }
        for entry in &result.summary.lock_age_exemptions {
            writeln!(
                writer,
                "  {}@{} — lock age exempt: {} ({})",
                entry.name,
                entry.version,
                entry.age_exemption.identity,
                entry.age_exemption.evidence
            )?;
        }
        for failure in &result.summary.lock_age_failures {
            writeln!(
                writer,
                "Lock age audit failed for {} ({}). See stderr for details.",
                crate::user_path::display(&failure.directory),
                failure.language.display_name(),
            )?;
        }
        // quiet モードではサマリのみ表示
        if self.verbosity == Verbosity::Quiet {
            return self.format_summary_with_pins(
                &result.summary,
                result.package_manager_syncs().count(),
                writer,
            );
        }

        // 各マニフェストをフォーマット
        for manifest in &result.summary.manifests {
            self.format_manifest_grouped(manifest, writer)?;
        }
        for sync in result.package_manager_syncs() {
            let prefix = self.dry_run_prefix();
            let path = crate::user_path::display(&sync.path);
            writeln!(
                writer,
                "{prefix}{path} (packageManager) {} → {}",
                sync.from, sync.to
            )?;
        }

        for workflow in result.summary.github_actions.iter().flatten() {
            use crate::domain::ReferenceOutcome;
            let path = crate::user_path::display(&workflow.path);
            for action in &workflow.actions {
                write!(writer, "{}{path}:{} ", self.dry_run_prefix(), action.line)?;
                let name = &action.action;
                match &action.outcome {
                    ReferenceOutcome::Updated {
                        from,
                        to,
                        reference,
                    } => {
                        if let Some(field) = &action.image_field {
                            write!(writer, "{field}: {from} → {to}")?;
                        } else {
                            write!(writer, "{name} {from} → {to} # {reference}")?;
                        }
                        if let Some(reason) = &action.age_exemption {
                            write!(
                                writer,
                                " (age exempt: {}, {})",
                                reason.identity, reason.evidence
                            )?;
                        }
                        writeln!(writer)?;
                    }
                    ReferenceOutcome::Skipped { reason } => {
                        writeln!(writer, "{name} skipped: {reason}")?
                    }
                    ReferenceOutcome::Failed { error } => {
                        writeln!(writer, "{name} failed: {error}")?
                    }
                }
            }
        }
        for module in result.summary.submodules.iter().flatten() {
            use crate::domain::SubmoduleOutcome;
            let prefix = self.dry_run_prefix();
            let path = &module.path;
            match &module.outcome {
                SubmoduleOutcome::Updated {
                    from,
                    to,
                    reference,
                } => {
                    let short_from: String = from.chars().take(8).collect();
                    let short_to: String = to.chars().take(8).collect();
                    writeln!(
                        writer,
                        "{prefix}{path} (Git submodule, {reference}) {short_from} -> {short_to}"
                    )?;
                }
                SubmoduleOutcome::Skipped { reason } => {
                    writeln!(writer, "{prefix}{path} (Git submodule) skipped: {reason}")?
                }
                SubmoduleOutcome::Failed { error } => {
                    writeln!(writer, "{prefix}{path} (Git submodule) failed: {error}")?
                }
            }
        }

        let errors: Vec<_> = result
            .errors
            .iter()
            .filter(|error| !error.is_warning())
            .collect();
        if !errors.is_empty() {
            writeln!(writer, "{}:", self.apply_color("Errors", Color::Red))?;
            for error in errors {
                crate::output::write_wrapped(writer, "  ✗ ", &error.to_string())?;
            }
            writeln!(writer)?;
        }

        let warnings: Vec<_> = result
            .errors
            .iter()
            .filter(|error| {
                matches!(
                    error,
                    crate::orchestrator::OrchestratorError::OsvWarning { .. }
                        | crate::orchestrator::OrchestratorError::OsvTradeoff { .. }
                        | crate::orchestrator::OrchestratorError::PackageManagerSyncWarning { .. }
                )
            })
            .collect();
        if !warnings.is_empty() {
            writeln!(writer, "{}:", self.apply_color("Warnings", Color::Yellow))?;
            for warning in warnings {
                let message = match warning {
                    crate::orchestrator::OrchestratorError::OsvTradeoff { package, report }
                        if self.verbosity != Verbosity::Verbose =>
                    {
                        report.describe_summary(package)
                    }
                    _ => warning.to_string(),
                };
                crate::output::write_wrapped(writer, "  ⚠ ", &message)?;
            }
            writeln!(writer)?;
        }
        let excluded: Vec<_> = result
            .errors
            .iter()
            .filter(|error| {
                matches!(
                    error,
                    crate::orchestrator::OrchestratorError::OsvCandidateExcluded { .. }
                )
            })
            .collect();
        if !excluded.is_empty() {
            writeln!(writer, "Notices:")?;
            if self.verbosity == Verbosity::Verbose {
                for notice in excluded {
                    crate::output::write_wrapped(writer, "  - ", &notice.to_string())?;
                }
            } else {
                writeln!(
                    writer,
                    "  OSV excluded {} vulnerable candidate(s); these notices did not stop the run. Details: --verbose.",
                    excluded.len()
                )?;
            }
            writeln!(writer)?;
        }

        // サマリをフォーマット
        self.format_summary_with_pins(
            &result.summary,
            result.package_manager_syncs().count(),
            writer,
        )?;

        Ok(())
    }

    fn format_summary(
        &self,
        summary: &UpdateSummary,
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        self.format_summary_with_pins(summary, 0, writer)
    }

    fn format_manifest(
        &self,
        manifest: &ManifestUpdateResult,
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        self.format_manifest_grouped(manifest, writer)
    }
}

impl TextFormatter {
    fn format_summary_with_pins(
        &self,
        summary: &UpdateSummary,
        pins: usize,
        writer: &mut dyn Write,
    ) -> std::io::Result<()> {
        let prefix = self.dry_run_prefix();
        // 更新数には書き込めなかった更新を含めず、別に数える
        let updates = summary.total_updates();
        let canceled = summary
            .manifests
            .iter()
            .flat_map(|manifest| &manifest.results)
            .filter(|result| result.cancellation().is_some())
            .count();
        let failed = summary.total_failed() - canceled;
        let skips = summary.total_skips();

        if let Some(label) = summary.reference_label() {
            return writeln!(
                writer,
                "{prefix}{label}: {updates} updated, {failed} failed, {skips} skipped"
            );
        }

        if self.verbosity == Verbosity::Quiet {
            // 最小限の出力
            if updates > 0 || failed > 0 || canceled > 0 {
                let mut failed_display = if failed > 0 {
                    format!(
                        ", {} failed",
                        self.apply_color(&failed.to_string(), Color::Red)
                    )
                } else {
                    String::new()
                };
                if canceled > 0 {
                    failed_display.push_str(&format!(", {canceled} canceled"));
                }
                writeln!(
                    writer,
                    "{}{} updated{}",
                    prefix,
                    self.apply_color(&updates.to_string(), Color::Green),
                    failed_display
                )?;
            } else if pins > 0 {
                writeln!(writer, "{prefix}{pins} packageManager pin(s) synchronized")?;
            } else {
                writeln!(writer, "{}{}", prefix, self.maybe_dimmed("No updates"))?;
            }
            return Ok(());
        }

        // 変更種別ごとにカウント
        let (major, minor, patch, new, unknown) = self.count_by_change_type(summary);

        // Normal/Verbose 出力
        writeln!(writer, "{}{}:", prefix, self.maybe_bold("Summary"))?;

        // 更新の内訳
        if updates > 0 {
            let mut parts = Vec::new();
            let color_pairs: &[(usize, Color, &str)] = &[
                (major, Color::Red, "major"),
                (minor, Color::Yellow, "minor"),
                (patch, Color::Green, "patch"),
                (new, Color::Cyan, "new"),
                (unknown, Color::Dimmed, "other"),
            ];
            for &(count, color, label) in color_pairs {
                if count > 0 {
                    parts.push(format!(
                        "{} {}",
                        self.apply_color(&count.to_string(), color),
                        label
                    ));
                }
            }
            writeln!(
                writer,
                "  {} package(s) updated ({})",
                self.apply_color(&updates.to_string(), Color::Green),
                parts.join(", ")
            )?;
        } else if pins == 0 {
            writeln!(writer, "  {}", self.maybe_dimmed("No packages updated"))?;
        }
        if pins > 0 {
            writeln!(writer, "  {pins} packageManager pin(s) synchronized")?;
        }

        // 書き込めなかった更新 (理由は各更新行の末尾にも出る)
        if failed > 0 {
            writeln!(
                writer,
                "  {} package(s) failed to update",
                self.apply_color(&failed.to_string(), Color::Red)
            )?;
        }
        if canceled > 0 {
            writeln!(
                writer,
                "  {} update{} canceled",
                self.apply_color(&canceled.to_string(), Color::Yellow),
                if canceled == 1 { "" } else { "s" }
            )?;
        }

        // スキップサマリ
        if skips > 0 {
            write!(
                writer,
                "  {} package(s) skipped",
                self.maybe_dimmed(&skips.to_string())
            )?;
            if self.verbosity == Verbosity::Verbose {
                let skip_counts = self.count_by_skip_reason(summary);
                if !skip_counts.is_empty() {
                    let parts: Vec<_> = skip_counts
                        .iter()
                        .map(|(reason, count)| format!("{} {}", count, reason))
                        .collect();
                    write!(writer, " ({})", self.maybe_dimmed(&parts.join(", ")))?;
                }
            }
            writeln!(writer)?;
        }

        // Verbose: 言語別の内訳を表示
        if self.verbosity == Verbosity::Verbose {
            writeln!(writer)?;
            writeln!(writer, "{}:", self.maybe_dimmed("By language"))?;
            for counts in summary.language_breakdown() {
                let lang_name = if self.color {
                    counts.language.to_string().cyan().to_string()
                } else {
                    counts.language.to_string()
                };
                let canceled = summary
                    .by_language(counts.language)
                    .flat_map(|manifest| &manifest.results)
                    .filter(|result| result.cancellation().is_some())
                    .count();
                let failed = counts.failed - canceled;
                let mut failed_display = if failed > 0 {
                    format!(
                        ", {} failed",
                        self.apply_color(&failed.to_string(), Color::Red)
                    )
                } else {
                    String::new()
                };
                if canceled > 0 {
                    failed_display.push_str(&format!(", {canceled} canceled"));
                }
                writeln!(
                    writer,
                    "  {}: {} updated{}, {} skipped",
                    lang_name,
                    self.apply_color(&counts.updates.to_string(), Color::Green),
                    failed_display,
                    self.maybe_dimmed(&counts.skips.to_string())
                )?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Dependency, VersionSpec, VersionSpecKind};
    use std::path::PathBuf;

    fn sample_dependency(name: &str, version: &str, is_dev: bool) -> Dependency {
        let spec = VersionSpec::new(VersionSpecKind::Caret, format!("^{}", version), version)
            .with_prefix("^");
        Dependency::new(name, spec, is_dev, Language::Node)
    }

    fn create_test_result() -> OrchestratorResult {
        let mut summary = UpdateSummary::new(false);
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("package.json"), Language::Node);

        // 本番依存 - マイナー更新
        let dep1 = sample_dependency("lodash", "4.17.21", false);
        manifest.add_result(UpdateResult::update(dep1, "4.18.0"));

        // 開発依存 - パッチ更新
        let dep2 = sample_dependency("typescript", "5.0.0", true);
        manifest.add_result(UpdateResult::update(dep2, "5.0.1"));

        // スキップ
        let dep3 = sample_dependency("express", "4.18.0", false);
        manifest.add_result(UpdateResult::skip(dep3, SkipReason::AlreadyLatest));

        summary.add_manifest(manifest);

        OrchestratorResult {
            summary,
            write_results: Vec::new(),
            errors: Vec::new(),
        }
    }

    #[test]
    fn test_version_change_type_major() {
        assert_eq!(
            VersionChangeType::from_versions("1.0.0", "2.0.0"),
            VersionChangeType::Major
        );
        assert_eq!(
            VersionChangeType::from_versions("0.9.0", "1.0.0"),
            VersionChangeType::Major
        );
    }

    #[test]
    fn test_version_change_type_minor() {
        assert_eq!(
            VersionChangeType::from_versions("1.0.0", "1.1.0"),
            VersionChangeType::Minor
        );
        assert_eq!(
            VersionChangeType::from_versions("1.0.0", "1.5.0"),
            VersionChangeType::Minor
        );
    }

    #[test]
    fn test_version_change_type_patch() {
        assert_eq!(
            VersionChangeType::from_versions("1.0.0", "1.0.1"),
            VersionChangeType::Patch
        );
        assert_eq!(
            VersionChangeType::from_versions("1.0.0", "1.0.10"),
            VersionChangeType::Patch
        );
    }

    #[test]
    fn test_version_change_type_with_v_prefix() {
        assert_eq!(
            VersionChangeType::from_versions("v1.0.0", "v2.0.0"),
            VersionChangeType::Major
        );
    }

    #[test]
    fn test_version_change_type_short_versions() {
        assert_eq!(
            VersionChangeType::from_versions("1.0", "2.0"),
            VersionChangeType::Major
        );
        assert_eq!(
            VersionChangeType::from_versions("1", "2"),
            VersionChangeType::Major
        );
    }

    #[test]
    fn test_text_formatter_new() {
        let formatter = TextFormatter::new(Verbosity::Normal, false);
        assert_eq!(formatter.verbosity, Verbosity::Normal);
        assert!(!formatter.dry_run);
        assert!(formatter.color);
    }

    #[test]
    fn unknown_release_date_is_not_displayed_as_epoch() {
        let formatter = TextFormatter::with_color(Verbosity::Normal, true, false);
        let mut output = Vec::new();
        formatter
            .format_update_line(
                "python",
                "3.14.7",
                "3.15.0",
                false,
                None,
                None,
                &[],
                false,
                None,
                false,
                6,
                &mut output,
            )
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("release date unknown"));
        assert!(!output.contains("1970"));
    }

    #[test]
    fn current_release_age_skip_uses_its_own_group_and_date() {
        use chrono::TimeZone;
        let date = chrono::Utc.with_ymd_and_hms(2024, 5, 30, 12, 0, 0).unwrap();
        let mut manifest =
            ManifestUpdateResult::new(std::path::PathBuf::from("package.json"), Language::Node);
        manifest.add_result(UpdateResult::skip_with_optional_date(
            sample_dependency("library", "2.0.0", false),
            SkipReason::CurrentVersionTooRecent,
            Some(date),
        ));
        let formatter = TextFormatter::with_color(Verbosity::Verbose, false, false);
        let mut output = Vec::new();
        formatter.format_manifest(&manifest, &mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("1 newer than --age:"), "{output}");
        assert!(output.contains("2.0.0  (2024/05/30 12:00)"), "{output}");
        assert!(!output.contains(" latest:"), "{output}");
    }

    /// #236: Cargo の直接依存の要求に合わせて選び直した更新と、据え置いた宣言を、
    /// 通常表示でも理由とともに示す。JSON では構造化して出す
    #[test]
    fn cargo_requirement_adjustments_are_explained() {
        use crate::domain::CargoRequirementConflict;
        let exact = |name: &str, version: &str| {
            let spec = VersionSpec::new(VersionSpecKind::Exact, format!("={version}"), version)
                .with_prefix("=");
            Dependency::new(name, spec, false, Language::Rust)
        };
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("Cargo.toml"), Language::Rust);
        manifest.add_result(UpdateResult::update(exact("gpui-base", "0.8.0"), "0.10.0"));
        manifest.add_result(
            UpdateResult::update(exact("gpui-pre", "0.3.9"), "0.3.12").with_cargo_requirement(
                CargoRequirementConflict {
                    candidate: "0.3.13".into(),
                    requirements: vec!["gpui-base 0.10.0 requires gpui-pre =0.3.12".into()],
                },
            ),
        );
        manifest.add_result(UpdateResult::skip(
            exact("gpui-kit", "0.8.0"),
            SkipReason::CargoRequirement(CargoRequirementConflict {
                candidate: "0.10.0".into(),
                requirements: vec![
                    "gpui-kit 0.10.0 requires gpui-pre =0.3.12".into(),
                    "Cargo.toml declares gpui-pre =0.3.9".into(),
                ],
            }),
        ));
        manifest.add_result(UpdateResult::skip(
            exact("solo", "1.0.0"),
            SkipReason::AlreadyLatest,
        ));
        let mut summary = UpdateSummary::new(true);
        summary.add_manifest(manifest);
        let result = OrchestratorResult {
            summary,
            write_results: Vec::new(),
            errors: Vec::new(),
        };

        for color in [false, true] {
            let formatter = TextFormatter::with_color(Verbosity::Normal, false, color);
            let mut output = Vec::new();
            formatter.format(&result, &mut output).unwrap();
            let output = String::from_utf8(output).unwrap();
            // 説明は 100 桁で折り返す (色の制御文字は桁数に数えない)
            assert!(
                output.lines().all(|line| console_width(line) <= 100),
                "{output}"
            );
            let flat = console_text(&output)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            // 選び直した更新の行の直後に、外した更新先と要求を示す (矢印は色の有無で変わる)
            assert!(
                flat.contains(
                    "0.3.12 [patch] (release date unknown) \
                     ↳ Cargo requirements exclude 0.3.13 \
                     (gpui-base 0.10.0 requires gpui-pre =0.3.12)"
                ),
                "{output}"
            );
            // 選び直さなかった更新には説明を付けない
            assert_eq!(
                flat.matches("Cargo requirements exclude").count(),
                2,
                "{output}"
            );
            assert!(
                flat.contains(
                    "gpui-kit remains at 0.8.0: Cargo requirements exclude 0.10.0 \
                     (gpui-kit 0.10.0 requires gpui-pre =0.3.12; Cargo.toml declares gpui-pre =0.3.9)"
                ),
                "{output}"
            );
        }
        let verbose = format_text(&result, Verbosity::Verbose);
        assert!(verbose.contains("held by Cargo requirements"), "{verbose}");

        // 通常の JSON でも、要求による据え置きはほかのスキップと違って出す
        let mut json = Vec::new();
        crate::output::JsonFormatter::new(Verbosity::Normal)
            .format(&result, &mut json)
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let manifest = &json["manifests"][0];
        let updates = manifest["updates"].as_array().unwrap();
        assert!(updates[0].get("cargo_requirement").is_none());
        assert_eq!(
            updates[1]["cargo_requirement"],
            serde_json::json!({
                "candidate": "0.3.13",
                "requirements": ["gpui-base 0.10.0 requires gpui-pre =0.3.12"],
            })
        );
        let skips = manifest["skips"].as_array().unwrap();
        assert_eq!(skips.len(), 1, "{json}");
        assert_eq!(skips[0]["name"], "gpui-kit");
        assert_eq!(skips[0]["version"], "0.8.0");
        assert_eq!(skips[0]["reason"], "cargo_requirement");
        assert_eq!(skips[0]["cargo_requirement"]["candidate"], "0.10.0");
        assert_eq!(
            skips[0]["cargo_requirement"]["requirements"][1],
            "Cargo.toml declares gpui-pre =0.3.9"
        );
    }

    #[test]
    fn test_dry_run_prefix() {
        let formatter = TextFormatter::with_color(Verbosity::Normal, true, false);
        assert_eq!(formatter.dry_run_prefix(), "(dry-run) ");

        let formatter = TextFormatter::with_color(Verbosity::Normal, false, false);
        assert_eq!(formatter.dry_run_prefix(), "");
    }

    #[test]
    fn test_format_skip_reason() {
        let formatter = TextFormatter::new(Verbosity::Normal, false);

        assert_eq!(formatter.format_skip_reason(&SkipReason::Pinned), "pinned");
        assert_eq!(
            formatter.format_skip_reason(&SkipReason::AlreadyLatest),
            "latest"
        );
        assert_eq!(
            formatter.format_skip_reason(&SkipReason::Excluded),
            "excluded"
        );
        assert_eq!(
            formatter.format_skip_reason(&SkipReason::NotInOnlyList),
            "not in --only"
        );
        assert!(
            formatter
                .format_skip_reason(&SkipReason::FetchFailed("timeout".to_string()))
                .contains("fetch failed")
        );
    }

    #[test]
    fn test_format_normal() {
        let formatter = TextFormatter::with_color(Verbosity::Normal, false, false);
        let result = create_test_result();
        let mut output = Vec::new();

        formatter.format(&result, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        assert!(output_str.contains("package.json"));
        assert!(output_str.contains("lodash"));
        assert!(output_str.contains("4.17.21"));
        assert!(output_str.contains("4.18.0"));
        assert!(output_str.contains("[minor]"));
        assert!(output_str.contains("typescript"));
        assert!(output_str.contains("[patch]"));
        assert!(output_str.contains("🔧"));
        assert!(output_str.contains("Summary:"));
        assert!(output_str.contains("2 package(s) updated"));
    }

    #[test]
    fn test_format_quiet() {
        let formatter = TextFormatter::with_color(Verbosity::Quiet, false, false);
        let result = create_test_result();
        let mut output = Vec::new();

        formatter.format(&result, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        // quiet モードは最小限であるべき
        assert!(output_str.contains("2 updated"));
        assert!(!output_str.contains("Summary:"));
    }

    #[test]
    fn test_format_verbose() {
        let formatter = TextFormatter::with_color(Verbosity::Verbose, false, false);
        let result = create_test_result();
        let mut output = Vec::new();

        formatter.format(&result, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        // verbose モードではスキップされたパッケージのバージョンと言語別内訳を表示するべき
        assert!(output_str.contains("express"));
        assert!(output_str.contains("4.18.0")); // バージョンが表示される
        assert!(output_str.contains("latest"));
        assert!(output_str.contains("By language:"));
    }

    #[test]
    fn test_format_dry_run() {
        let formatter = TextFormatter::with_color(Verbosity::Normal, true, false);
        let result = create_test_result();
        let mut output = Vec::new();

        formatter.format(&result, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        assert!(output_str.contains("(dry-run)"));
    }

    #[test]
    fn test_format_summary_no_updates() {
        let formatter = TextFormatter::with_color(Verbosity::Normal, false, false);
        let summary = UpdateSummary::new(false);
        let mut output = Vec::new();

        formatter.format_summary(&summary, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        assert!(output_str.contains("No packages updated"));
    }

    #[test]
    fn test_format_summary_quiet_no_updates() {
        let formatter = TextFormatter::with_color(Verbosity::Quiet, false, false);
        let summary = UpdateSummary::new(false);
        let mut output = Vec::new();

        formatter.format_summary(&summary, &mut output).unwrap();
        let output_str = String::from_utf8(output).unwrap();

        assert!(output_str.contains("No updates"));
    }

    /// 書き込めなかった更新を含む結果。`failed` に挙げた名前の更新を書き込めなかったことにする
    fn create_result_with_write_failures(failed: &[&str]) -> OrchestratorResult {
        let mut summary = UpdateSummary::new(false);
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("package.json"), Language::Node);
        // 本番依存 - マイナー更新
        manifest.add_result(UpdateResult::update(
            sample_dependency("lodash", "4.17.21", false),
            "4.18.0",
        ));
        // 本番依存 - メジャー更新
        manifest.add_result(UpdateResult::update(
            sample_dependency("react", "18.0.0", false),
            "19.0.0",
        ));
        // 開発依存 - パッチ更新
        manifest.add_result(UpdateResult::update(
            sample_dependency("typescript", "5.0.0", true),
            "5.0.1",
        ));
        manifest.add_result(UpdateResult::skip(
            sample_dependency("express", "4.18.0", false),
            SkipReason::AlreadyLatest,
        ));
        for index in 0..manifest.results.len() {
            if failed.contains(&manifest.results[index].package_name()) {
                let reason = format!(
                    "Failed to update {}",
                    manifest.results[index].package_name()
                );
                manifest.record_write_error(index, reason);
            }
        }
        summary.add_manifest(manifest);

        OrchestratorResult {
            summary,
            write_results: Vec::new(),
            errors: Vec::new(),
        }
    }

    /// 端末の色の制御文字 (`ESC [ ... m`) を除いた表示
    fn console_text(text: &str) -> String {
        let mut shown = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                for code in chars.by_ref() {
                    if code == 'm' {
                        break;
                    }
                }
            } else {
                shown.push(c);
            }
        }
        shown
    }

    /// 色の制御文字を除いた 1 行の桁数
    fn console_width(line: &str) -> usize {
        console_text(line).chars().count()
    }

    fn format_text(result: &OrchestratorResult, verbosity: Verbosity) -> String {
        let formatter = TextFormatter::with_color(verbosity, false, false);
        let mut output = Vec::new();
        formatter.format(result, &mut output).unwrap();
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn test_format_counts_write_failures_apart_from_updates() {
        // 回帰 (#21): 書き込めなかった更新は見出しと Summary の更新数に入れず、
        // 別に数える。一覧の行には印を付けて残す
        let result = create_result_with_write_failures(&["react", "typescript"]);

        let output = format_text(&result, Verbosity::Normal);
        assert!(output.contains("— 1 update, 2 failed, 1 skip"), "{output}");
        let line = |name: &str| {
            output
                .lines()
                .find(|line| line.trim_start().starts_with(name))
                .unwrap_or_else(|| panic!("{name} の行が無い: {output}"))
                .to_string()
        };
        assert!(!line("lodash").contains("failed:"));
        assert!(
            line("react")
                .ends_with("[major] (release date unknown) [failed: Failed to update react]"),
            "{output}"
        );
        assert!(
            line("typescript").ends_with("🔧 [failed: Failed to update typescript]"),
            "{output}"
        );
        assert!(
            output.contains("1 package(s) updated (1 minor)"),
            "{output}"
        );
        assert!(output.contains("2 package(s) failed to update"), "{output}");

        let quiet = format_text(&result, Verbosity::Quiet);
        assert_eq!(quiet.trim(), "1 updated, 2 failed");

        let verbose = format_text(&result, Verbosity::Verbose);
        assert!(
            verbose.contains(": 1 updated, 2 failed, 1 skipped"),
            "{verbose}"
        );
    }

    #[test]
    fn test_format_shows_manifest_whose_updates_all_failed() {
        // 全更新を書き込めなかったマニフェストも、スキップの要約にせず更新の行を出す
        let result = create_result_with_write_failures(&["lodash", "react", "typescript"]);

        let output = format_text(&result, Verbosity::Normal);
        assert!(output.contains("— 0 updates, 3 failed, 1 skip"), "{output}");
        assert_eq!(output.matches("[failed:").count(), 3, "{output}");
        assert!(output.contains("No packages updated"), "{output}");
        assert!(output.contains("3 package(s) failed to update"), "{output}");

        let quiet = format_text(&result, Verbosity::Quiet);
        assert_eq!(quiet.trim(), "0 updated, 3 failed");
    }

    #[test]
    fn test_format_failure_reason_stays_on_update_line() {
        let reason = "bun install failed: resolving dependencies\r\n\n\terror: bun-types@1.4.4 was published within minimum release age\nerror: bun-types@1.4.4 failed to resolve";
        let single_line = "bun install failed: resolving dependencies error: bun-types@1.4.4 was published within minimum release age error: bun-types@1.4.4 failed to resolve";
        for git in [false, true] {
            for color in [false, true] {
                for verbosity in [Verbosity::Normal, Verbosity::Verbose] {
                    let mut result = create_result_with_write_failures(&["react"]);
                    for update in &mut result.summary.manifests[0].results {
                        if update.package_name() == "react" {
                            update.record_write_error(reason);
                            if git && let UpdateResult::Update { dependency, .. } = update {
                                dependency.git_source = Some(GitSource::new(
                                    "https://example.com/library.git",
                                    GitReference::Tag("v18.0.0".into()),
                                ));
                            }
                        }
                    }
                    let formatter = TextFormatter::with_color(verbosity, false, color);
                    let mut output = Vec::new();
                    formatter.format(&result, &mut output).unwrap();
                    let output = String::from_utf8(output).unwrap();
                    let line = output.lines().find(|line| line.contains("react")).unwrap();
                    let suffix = if color {
                        format!("✗ failed: {single_line}").red().to_string()
                    } else {
                        format!("[failed: {single_line}]")
                    };
                    assert!(line.ends_with(&suffix), "{output}");
                    assert_eq!(line.contains("[git]"), git, "{output}");
                    assert_eq!(output.matches(single_line).count(), 1, "{output}");
                    assert!(!output.contains('\r'), "{output}");
                    let success = output.lines().find(|line| line.contains("lodash")).unwrap();
                    assert!(!success.contains("failed:"), "{output}");
                }
            }
        }
    }

    fn shared_failure_result() -> OrchestratorResult {
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("package.json"), Language::Node);
        for index in 0..30 {
            let mut update = UpdateResult::update(
                sample_dependency(&format!("package-{index:02}"), "1.0.0", index >= 2),
                "1.1.0",
            );
            update.record_write_error("lock verification failed; update canceled: final lock OSV verification failed: sanitizer@3.4.15, 3.4.17 is vulnerable (TEST-ADVISORY-A, TEST-ADVISORY-B); risk-reduction conditions not met");
            manifest.add_result(update);
        }
        manifest.add_result(UpdateResult::update(
            sample_dependency("independent", "1.0.0", false),
            "1.0.1",
        ));
        let mut summary = UpdateSummary::new(false);
        summary.add_manifest(manifest);
        OrchestratorResult {
            summary,
            write_results: Vec::new(),
            errors: Vec::new(),
        }
    }

    #[test]
    fn shared_failures_show_one_reason_and_a_preview_across_dependency_groups() {
        let result = shared_failure_result();
        for color in [false, true] {
            let formatter = TextFormatter::with_color(Verbosity::Normal, false, color);
            let mut output = Vec::new();
            formatter.format(&result, &mut output).unwrap();
            let output = String::from_utf8(output).unwrap();
            assert!(
                output.contains("— 1 update, 30 failed, 0 skips"),
                "{output}"
            );
            assert_eq!(
                output.matches("Failure #1 (30 packages)").count(),
                1,
                "{output}"
            );
            for id in ["TEST-ADVISORY-A", "TEST-ADVISORY-B"] {
                assert_eq!(output.matches(id).count(), 1, "{output}");
            }
            for name in ["package-00", "package-01", "package-02", "independent"] {
                assert!(output.contains(name), "{output}");
            }
            assert!(!output.contains("package-03"), "{output}");
            assert!(!output.contains("package-29"), "{output}");
            assert_eq!(output.matches("failed: #1").count(), 3, "{output}");
            assert!(
                output.contains("27 more failed updates (#1); use --verbose"),
                "{output}"
            );
            assert!(
                output.contains("30 package(s) failed to update"),
                "{output}"
            );
            let reason_lines: Vec<_> = output
                .lines()
                .filter(|line| line.starts_with("    "))
                .collect();
            assert!(reason_lines.len() > 1, "{output}");
            assert!(
                reason_lines.iter().all(|line| line.chars().count() <= 100),
                "{output}"
            );
        }
        assert_eq!(
            format_text(&result, Verbosity::Quiet).trim(),
            "1 updated, 30 failed"
        );
        let verbose = format_text(&result, Verbosity::Verbose);
        assert!(!verbose.contains("Failure #1"), "{verbose}");
        assert!(!verbose.contains("more failed updates"), "{verbose}");
        assert_eq!(verbose.matches("TEST-ADVISORY-A").count(), 30, "{verbose}");
        for index in 0..30 {
            assert!(
                verbose.contains(&format!("package-{index:02}")),
                "{verbose}"
            );
        }

        // 表示の省略は結果を変更せず、JSON には全件の元の理由を残す。
        let mut json = Vec::new();
        crate::output::JsonFormatter::new(Verbosity::Normal)
            .format(&result, &mut json)
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let failed = json["manifests"][0]["failed"].as_array().unwrap();
        assert_eq!(failed.len(), 30);
        assert!(
            failed
                .iter()
                .all(|entry| entry["error"].as_str().unwrap().contains("TEST-ADVISORY-A"))
        );
        assert_eq!(json["summary"]["updates"], 1);
        assert_eq!(json["summary"]["failed"], 30);
    }

    #[test]
    fn shared_failure_numbers_are_local_and_keep_single_failures_inline() {
        let mut result = create_result_with_write_failures(&["lodash", "react", "typescript"]);
        let manifest = &mut result.summary.manifests[0];
        manifest.results[0].record_write_error("first common failure");
        manifest.results[1].record_write_error("first common failure");
        let mut other = manifest.clone();
        other.path = PathBuf::from("other/package.json");
        other.results[0].record_write_error("different common failure");
        other.results[1].record_write_error("different common failure");
        result.summary.add_manifest(other);
        let output = format_text(&result, Verbosity::Normal);
        assert_eq!(
            output.matches("Failure #1 (2 packages)").count(),
            2,
            "{output}"
        );
        assert!(!output.contains("Failure #2"), "{output}");
        assert_eq!(
            output.matches("first common failure").count(),
            1,
            "{output}"
        );
        assert_eq!(
            output.matches("different common failure").count(),
            1,
            "{output}"
        );
        assert_eq!(
            output
                .matches("[failed: Failed to update typescript]")
                .count(),
            2,
            "{output}"
        );
        assert!(!output.contains("more failed updates"), "{output}");
    }

    #[test]
    fn shared_failures_keep_git_updates_and_individual_diagnostics() {
        let mut result = shared_failure_result();
        if let UpdateResult::Update { dependency, .. } = &mut result.summary.manifests[0].results[0]
        {
            dependency.git_source = Some(GitSource::new(
                "https://example.com/library.git",
                GitReference::Tag("v1.0.0".into()),
            ));
        }
        if let UpdateResult::Update { osv_skipped, .. } =
            &mut result.summary.manifests[0].results[29]
        {
            osv_skipped.push("1.2.0 (TEST-ADVISORY-C)".into());
        }
        let output = format_text(&result, Verbosity::Normal);
        assert!(output.contains("[git] [failed: #1]"), "{output}");
        assert!(output.contains("package-29"), "{output}");
        assert!(
            output.contains("OSV: 1 candidate(s) excluded; details: --verbose"),
            "{output}"
        );
        assert!(!output.contains("TEST-ADVISORY-C"), "{output}");
        assert!(format_text(&result, Verbosity::Verbose).contains("TEST-ADVISORY-C"));
        assert!(output.contains("26 more failed updates (#1)"), "{output}");
    }

    #[test]
    fn canceled_updates_keep_risk_warnings_without_repeating_the_recovery_cause() {
        use crate::domain::UpdateCancellation;
        use crate::orchestrator::OrchestratorError;
        use crate::osv::{AdvisoryGroup, RiskTradeoff, Severity};
        for recovered in [false, true] {
            let mut result = shared_failure_result();
            for update in &mut result.summary.manifests[0].results {
                if let Some(reason) = update.write_error().map(str::to_owned) {
                    update.record_cancellation(
                        reason,
                        UpdateCancellation {
                            lock_verification: true,
                            recovered,
                        },
                    );
                }
            }
            if let UpdateResult::Update {
                dependency,
                osv_risk_tradeoff,
                ..
            } = &mut result.summary.manifests[0].results[29]
            {
                dependency.name = "framework".into();
                *osv_risk_tradeoff = Some(RiskTradeoff {
                    baseline_versions: vec!["1.0.1".into()],
                    candidate_versions: vec!["1.1.0".into()],
                    fixed: vec![AdvisoryGroup {
                        ids: vec!["TEST-FIX".into()],
                        severity: Severity::High,
                    }],
                    introduced: vec![],
                    retained_versions: vec![],
                    retained: vec![AdvisoryGroup {
                        ids: vec!["TEST-RETAINED".into()],
                        severity: Severity::Critical,
                    }],
                });
            }
            result.errors.push(OrchestratorError::OsvCandidateExcluded {
                package: "framework".into(),
                version: "1.0.2".into(),
                advisories: vec!["TEST-EXCLUDED".into()],
            });
            let output = format_text(&result, Verbosity::Normal);
            let flattened = output.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                output.contains("— 1 update, 30 canceled, 0 skips"),
                "{output}"
            );
            assert!(output.contains("30 updates canceled"), "{output}");
            assert!(!output.contains("30 failed"), "{output}");
            assert!(!output.contains("Failure #1"), "{output}");
            assert!(
                !output.contains("final lock OSV verification failed"),
                "{output}"
            );
            assert!(!output.contains("Errors:"), "{output}");
            assert!(output.contains("Notices:"), "{output}");
            assert!(
                output.contains("these notices did not stop the run"),
                "{output}"
            );
            assert!(output.contains("framework 1.0.1 -> 1.1.0"), "{output}");
            assert!(
                flattened.contains("known vulnerabilities remain"),
                "{output}"
            );
            for count in ["fixed: 1", "introduced: 0", "retained: 1"] {
                assert!(flattened.contains(count), "{output}");
            }
            assert_eq!(
                flattened.contains("candidate not applied"),
                recovered,
                "{output}"
            );
            assert_eq!(
                flattened.contains("recovery incomplete"),
                !recovered,
                "{output}"
            );
            for id in ["TEST-FIX", "TEST-RETAINED", "TEST-EXCLUDED"] {
                assert!(!output.contains(id), "{output}");
                assert!(format_text(&result, Verbosity::Verbose).contains(id));
            }
            assert_eq!(
                format_text(&result, Verbosity::Quiet).trim(),
                "1 updated, 30 canceled"
            );
            let verbose = format_text(&result, Verbosity::Verbose);
            assert_eq!(verbose.matches("[canceled:").count(), 30, "{verbose}");
            assert!(
                verbose.contains("1 updated, 30 canceled, 0 skipped"),
                "{verbose}"
            );
            let mut json = vec![];
            crate::output::JsonFormatter::new(Verbosity::Normal)
                .format(&result, &mut json)
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
            assert_eq!(json["summary"]["failed"], 30);
            assert_eq!(json["manifests"][0]["failed"].as_array().unwrap().len(), 30);
            assert!(
                json["manifests"][0]["failed"][29]["osv_risk_tradeoff"]["retained"][0]["ids"][0]
                    .as_str()
                    .unwrap()
                    .contains("TEST-RETAINED")
            );
        }
    }

    #[test]
    fn genuine_errors_and_osv_lookup_warnings_keep_separate_sections() {
        use crate::orchestrator::OrchestratorError;
        let mut result = create_result_with_write_failures(&["react"]);
        // 原因の文言だけでは取り消し扱いにしない。
        result.summary.manifests[0].results[1]
            .record_write_error("lock verification failed; update canceled: write failed");
        result.errors.push(OrchestratorError::WriteError {
            path: "package.json".into(),
            message: "permission denied".into(),
        });
        result.errors.push(OrchestratorError::OsvWarning {
            package: "library".into(),
            message: "OSV check failed: offline".into(),
        });
        let output = format_text(&result, Verbosity::Normal);
        assert!(output.contains("1 failed"), "{output}");
        assert!(!output.contains("1 canceled"), "{output}");
        let (errors, warnings) = output.split_once("Warnings:").unwrap();
        assert!(errors.contains("Errors:"), "{output}");
        assert!(errors.contains("permission denied"), "{output}");
        assert!(!errors.contains("offline"), "{output}");
        assert!(warnings.contains("OSV check failed: offline"), "{output}");
        assert!(result.errors[1].is_warning());
        assert!(!result.errors[0].is_warning());
    }

    #[test]
    fn test_format_without_write_failures_keeps_counts_unchanged() {
        // 書き込めなかった更新が無いときは、件数の表示を変えない
        let result = create_result_with_write_failures(&[]);

        let output = format_text(&result, Verbosity::Normal);
        assert!(output.contains("— 3 updates, 1 skip"), "{output}");
        assert!(!output.contains("failed"), "{output}");
        assert_eq!(format_text(&result, Verbosity::Quiet).trim(), "3 updated");
    }

    #[test]
    fn test_count_by_change_type() {
        let formatter = TextFormatter::new(Verbosity::Normal, false);
        let mut summary = UpdateSummary::new(false);
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("package.json"), Language::Node);

        // メジャー
        let dep1 = sample_dependency("pkg1", "1.0.0", false);
        manifest.add_result(UpdateResult::update(dep1, "2.0.0"));

        // マイナー
        let dep2 = sample_dependency("pkg2", "1.0.0", false);
        manifest.add_result(UpdateResult::update(dep2, "1.1.0"));

        // パッチ
        let dep3 = sample_dependency("pkg3", "1.0.0", false);
        manifest.add_result(UpdateResult::update(dep3, "1.0.1"));

        summary.add_manifest(manifest);

        let (major, minor, patch, new, unknown) = formatter.count_by_change_type(&summary);
        assert_eq!(major, 1);
        assert_eq!(minor, 1);
        assert_eq!(patch, 1);
        assert_eq!(new, 0);
        assert_eq!(unknown, 0);
    }

    #[test]
    fn test_count_by_change_type_with_unknown() {
        let formatter = TextFormatter::new(Verbosity::Normal, false);
        let mut summary = UpdateSummary::new(false);
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("package.json"), Language::Node);

        // 不明 (非 semver バージョン)
        let dep1 = sample_dependency("pkg1", "latest", false);
        manifest.add_result(UpdateResult::update(dep1, "2.0.0"));

        summary.add_manifest(manifest);

        let (major, minor, patch, new, unknown) = formatter.count_by_change_type(&summary);
        assert_eq!(major, 0);
        assert_eq!(minor, 0);
        assert_eq!(patch, 0);
        assert_eq!(new, 0);
        assert_eq!(unknown, 1);
    }

    #[test]
    fn test_count_by_change_type_with_new() {
        let formatter = TextFormatter::new(Verbosity::Normal, false);
        let mut summary = UpdateSummary::new(false);
        let mut manifest = ManifestUpdateResult::new(PathBuf::from("Gemfile"), Language::Ruby);

        // 新規 (以前のバージョンなし - 空文字列)
        let spec = VersionSpec::new(VersionSpecKind::Any, "", "");
        let dep1 = Dependency::new("rmagick", spec, false, Language::Ruby);
        manifest.add_result(UpdateResult::update(dep1, "6.1.5"));

        summary.add_manifest(manifest);

        let (major, minor, patch, new, unknown) = formatter.count_by_change_type(&summary);
        assert_eq!(major, 0);
        assert_eq!(minor, 0);
        assert_eq!(patch, 0);
        assert_eq!(new, 1);
        assert_eq!(unknown, 0);
    }

    #[test]
    fn test_version_change_type_new() {
        // 空のバージョンは新規追加
        assert_eq!(
            VersionChangeType::from_versions("", "1.0.0"),
            VersionChangeType::New
        );
        // ダッシュもバージョンなし扱い
        assert_eq!(
            VersionChangeType::from_versions("-", "1.0.0"),
            VersionChangeType::New
        );
    }

    #[test]
    fn test_version_change_type_with_prerelease() {
        // プレリリースサフィックス付きバージョン（-で分割されるため数値部分のみ比較）
        assert_eq!(
            VersionChangeType::from_versions("1.0.0-alpha", "2.0.0"),
            VersionChangeType::Major
        );
        assert_eq!(
            VersionChangeType::from_versions("1.0.0-beta.1", "1.1.0"),
            VersionChangeType::Minor
        );
    }

    #[test]
    fn test_version_change_type_unknown() {
        // パースできないバージョン
        assert_eq!(
            VersionChangeType::from_versions("latest", "2.0.0"),
            VersionChangeType::Unknown
        );
        assert_eq!(
            VersionChangeType::from_versions("abc", "def"),
            VersionChangeType::Unknown
        );
    }

    #[test]
    fn test_version_change_type_label() {
        // ラベル文字列の確認
        assert_eq!(VersionChangeType::Major.label(), "major");
        assert_eq!(VersionChangeType::Minor.label(), "minor");
        assert_eq!(VersionChangeType::Patch.label(), "patch");
        assert_eq!(VersionChangeType::New.label(), "new");
        assert_eq!(VersionChangeType::Unknown.label(), "?");
    }

    #[test]
    fn test_version_change_type_same_major_minor_different_patch() {
        // パッチのみ異なる場合
        assert_eq!(
            VersionChangeType::from_versions("1.2.3", "1.2.10"),
            VersionChangeType::Patch
        );
    }

    #[test]
    fn test_version_change_type_four_segment() {
        // 4セグメントバージョン（Ruby等、3セグメント目までで比較）
        assert_eq!(
            VersionChangeType::from_versions("1.2.3.4", "2.0.0.0"),
            VersionChangeType::Major
        );
    }

    /// 回帰テスト: ChangeLevel への委譲で judge (--max-change) と分類が揃う。
    /// 以前の独自 u64 パーサは u64 超の数値で Unknown、大文字 V 接頭辞で
    /// Unknown になり、judge の分類と食い違っていた。
    #[test]
    fn test_version_change_type_matches_change_level_semantics() {
        // u64 を超える数値コアでも任意桁10進で比較される
        assert_eq!(
            VersionChangeType::from_versions("18446744073709551616.0.0", "2.0.0"),
            VersionChangeType::Major
        );
        // 大文字 V 接頭辞も numeric_core 側で除去される
        assert_eq!(
            VersionChangeType::from_versions("V1.0.0", "V2.0.0"),
            VersionChangeType::Major
        );
        // qualifier セグメント (数値なし) は無視され Patch 扱い
        assert_eq!(
            VersionChangeType::from_versions("5.0.0.RELEASE", "5.0.1"),
            VersionChangeType::Patch
        );
    }
}
