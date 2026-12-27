//! #236: 同じ Cargo の解決単位の直接依存どうしの要求に合わせて、更新先を選び直す。
//!
//! 偽 crates.io (local-registry) の版と index を実行のキャッシュへ入れて depup を動かし
//! (ネットワークには出ない)、書いたマニフェストを本物の Cargo に解かせる。

use super::*;
use crate::cargo_scope::tests::TableResolver;
use crate::cli::CliArgs;
use crate::manifest::detect_manifests;
use crate::orchestrator::{OrchestratorResult, node_preflight};
use crate::registry::index_releases;
use crate::test_support::local_registry::{IndexDep, LocalRegistry, TestProject};
use crate::update::VersionInfo;
use clap::Parser;

fn req(text: &str) -> VersionReq {
    VersionReq::parse(text).unwrap()
}

#[test]
fn bounded_requirements_name_an_upper_limit() {
    for text in ["=1.2.3", "~1.2", "<1.5", "<=1.5", "1.2.*", ">=1.0, <1.4"] {
        assert!(bounded(&req(text)), "{text}");
    }
    for text in ["1.2", "^0.3.9", ">=1.0", ">1.0", "*"] {
        assert!(!bounded(&req(text)), "{text}");
    }
}

#[test]
fn shared_bounded_needs_two_declarations_and_an_upper_limit() {
    let shared = shared_bounded([
        ("serde", false),
        ("serde", false),
        ("gpui-pre", false),
        ("gpui-pre", true),
        ("solo", true),
    ]);
    assert_eq!(shared, BTreeSet::from(["gpui-pre".to_string()]));
}

/// 依存元 `gpui-base` の各版が、別名 `gpui` で `gpui-pre` を完全一致で要求する (上流の
/// gpui-kit と同じ形)。`solo` は無関係な更新
fn registry() -> LocalRegistry {
    let registry = LocalRegistry::new();
    for version in ["0.3.9", "0.3.10", "0.3.11", "0.3.12", "0.3.13"] {
        registry.publish("gpui-pre", version, &[]);
    }
    for (version, pre) in [
        ("0.8.0", "=0.3.9"),
        ("0.9.0", "=0.3.11"),
        ("0.10.0", "=0.3.12"),
    ] {
        let gpui = IndexDep {
            package: Some("gpui-pre".into()),
            ..IndexDep::normal("gpui", pre)
        };
        registry.publish_with("gpui-base", version, &[gpui]);
    }
    for version in ["1.0.0", "1.1.0"] {
        registry.publish("solo", version, &[]);
    }
    registry
}

const PACKAGES: [&str; 3] = ["gpui-base", "gpui-pre", "solo"];

const DEPENDENCIES: &str = "gpui-base = \"=0.8.0\"\n\
                            gpui = { package = \"gpui-pre\", version = \"=0.3.9\" }\n\
                            solo = \"1.0.0\"\n";

fn package(dependencies: &str) -> String {
    format!(
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{dependencies}"
    )
}

/// 偽 crates.io の版の一覧と index を実行のキャッシュへ入れた orchestrator
async fn orchestrator(registry: &LocalRegistry, root: &Path, flags: &[&str]) -> Orchestrator {
    let root = root.to_str().unwrap();
    let args = ["depup", root, "--no-age", "--no-osv"]
        .into_iter()
        .chain(flags.iter().copied());
    let orchestrator = Orchestrator::new(CliArgs::parse_from(args)).unwrap();
    let released = orchestrator.evaluated_at - chrono::Duration::days(60);
    for package in PACKAGES {
        let releases = index_releases(&registry.index(package), package).unwrap();
        let versions = releases
            .iter()
            .filter(|release| !release.yanked)
            .map(|release| VersionInfo::new(release.version.clone(), released))
            .collect();
        orchestrator
            .versions
            .cache
            .lock()
            .await
            .insert((Language::Rust, package.into()), versions);
        orchestrator
            .versions
            .published
            .lock()
            .await
            .insert(package.into(), Arc::new(Ok(releases)));
    }
    orchestrator
}

/// `root` の全マニフェストを、Cargo が `root` の workspace と答える単位として処理する
async fn run(orchestrator: &Orchestrator, root: &Path) -> (OrchestratorResult, TableResolver) {
    let manifests = detect_manifests(root);
    let mut resolver = TableResolver::default();
    for manifest in &manifests {
        resolver.known(&manifest.path, root);
    }
    let result = orchestrator
        .process_manifests_with_auditor(
            &manifests,
            &mut Progress::new(false),
            &node_preflight::PnpmLockAuditor(&orchestrator.npm),
            &resolver,
        )
        .await;
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    (result, resolver)
}

/// 依存キー `key` の宣言の結果 (`manifest` は実行のルートからの相対パス)
fn outcome<'a>(result: &'a OrchestratorResult, manifest: &str, key: &str) -> &'a UpdateResult {
    result
        .summary
        .manifests
        .iter()
        .filter(|candidate| candidate.path.ends_with(manifest))
        .flat_map(|candidate| &candidate.results)
        .find(|candidate| candidate.dependency().manifest_name() == key)
        .unwrap_or_else(|| panic!("{manifest} の {key} の結果が無い"))
}

fn new_version(result: &UpdateResult) -> Option<&str> {
    match result {
        UpdateResult::Update { new_version, .. } => Some(new_version),
        UpdateResult::Skip { .. } => None,
    }
}

fn conflict(result: &UpdateResult) -> Option<&CargoRequirementConflict> {
    match result {
        UpdateResult::Update {
            cargo_requirement, ..
        } => cargo_requirement.as_ref(),
        UpdateResult::Skip {
            reason: SkipReason::CargoRequirement(conflict),
            ..
        } => Some(conflict),
        UpdateResult::Skip { .. } => None,
    }
}

fn explained(candidate: &str, requirements: &[&str]) -> CargoRequirementConflict {
    CargoRequirementConflict {
        candidate: candidate.into(),
        requirements: requirements.iter().map(|text| text.to_string()).collect(),
    }
}

/// 依存元の新しい版が要求する版へ依存先を下げ、無関係な更新は残す。dry-run と通常の実行で
/// 同じ結果になり、通常の実行が書いたマニフェストを本物の Cargo が解ける
#[tokio::test]
async fn the_dependency_follows_the_version_its_dependent_requires() {
    let registry = registry();
    let project = TestProject::new(&registry, &package(DEPENDENCIES));
    project.cargo_ok(&["generate-lockfile"]);
    let modes: [&[&str]; 2] = [&["--include-pinned", "--dry-run"], &["--include-pinned"]];
    for flags in modes {
        let orchestrator = orchestrator(&registry, project.path(), flags).await;
        let (result, _) = run(&orchestrator, project.path()).await;
        let base = outcome(&result, "Cargo.toml", "gpui-base");
        assert_eq!(new_version(base), Some("0.10.0"), "{flags:?}");
        assert_eq!(conflict(base), None, "{flags:?}");
        let pre = outcome(&result, "Cargo.toml", "gpui");
        assert_eq!(new_version(pre), Some("0.3.12"), "{flags:?}");
        assert_eq!(
            conflict(pre),
            Some(&explained(
                "0.3.13",
                &["gpui-base 0.10.0 requires gpui-pre =0.3.12"]
            )),
            "{flags:?}"
        );
        let solo = outcome(&result, "Cargo.toml", "solo");
        assert_eq!(new_version(solo), Some("1.1.0"), "{flags:?}");
        assert_eq!(conflict(solo), None, "{flags:?}");
        assert_eq!(result.summary.total_updates(), 3, "{flags:?}");
    }
    let manifest = project.read("Cargo.toml");
    for written in [
        "gpui-base = \"=0.10.0\"",
        "gpui = { package = \"gpui-pre\", version = \"=0.3.12\" }",
        "solo = \"1.1.0\"",
    ] {
        assert!(manifest.contains(written), "{manifest}");
    }
    project.cargo_ok(&["update"]);
    assert_eq!(project.locked_versions("gpui-base"), ["0.10.0"]);
    assert_eq!(project.locked_versions("gpui-pre"), ["0.3.12"]);
    assert_eq!(project.locked_versions("solo"), ["1.1.0"]);

    // 1 件ずつ判定した組 (以前の結果) は Cargo が解けない
    project.write(
        "Cargo.toml",
        &package(
            "gpui-base = \"=0.10.0\"\n\
             gpui = { package = \"gpui-pre\", version = \"=0.3.13\" }\n\
             solo = \"1.1.0\"\n",
        ),
    );
    let (resolved, output) = project.cargo(&["update"]);
    assert!(!resolved, "{output}");
}

/// 更新しない依存元の要求も効く。依存先を下げられる版が無ければ、今の要求に据え置く
#[tokio::test]
async fn a_held_dependent_holds_its_dependency() {
    let registry = registry();
    let project = TestProject::new(&registry, &package(DEPENDENCIES));
    let flags = ["--include-pinned", "--dry-run", "--exclude", "gpui-base"];
    let orchestrator = orchestrator(&registry, project.path(), &flags).await;
    let (result, _) = run(&orchestrator, project.path()).await;
    let pre = outcome(&result, "Cargo.toml", "gpui");
    assert_eq!(new_version(pre), None);
    assert_eq!(
        conflict(pre),
        Some(&explained(
            "0.3.13",
            &["gpui-base 0.8.0 requires gpui-pre =0.3.9"]
        ))
    );
    assert_eq!(
        new_version(outcome(&result, "Cargo.toml", "solo")),
        Some("1.1.0")
    );
    // 据え置いたマニフェストも、更新があれば書き換わる (dry-run では書かない)
    assert!(result.summary.manifests[0].modified);
    assert_eq!(project.read("Cargo.toml"), package(DEPENDENCIES));
}

/// `[workspace.dependencies]` の宣言は、依存を宣言しないメンバーが継承していても効く。
/// 継承されていない宣言は、Cargo の解決に入らないので要求に数えない
#[tokio::test]
async fn inherited_workspace_declarations_are_aligned() {
    let registry = registry();
    for (inherited, aligned) in [("gpui-base = { workspace = true }\n", true), ("", false)] {
        let project = TestProject::new(
            &registry,
            "[workspace]\nmembers = [\"crates/app\"]\nresolver = \"2\"\n\n\
             [workspace.dependencies]\n\
             gpui-base = \"=0.8.0\"\n\
             gpui = { package = \"gpui-pre\", version = \"=0.3.9\" }\n",
        );
        project.write(
            "crates/app/Cargo.toml",
            &format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\n{inherited}gpui = {{ workspace = true }}\n"
            ),
        );
        project.write("crates/app/src/lib.rs", "");
        let orchestrator = orchestrator(&registry, project.path(), &["--include-pinned"]).await;
        let (result, _) = run(&orchestrator, project.path()).await;
        let pre = outcome(&result, "Cargo.toml", "gpui");
        if aligned {
            assert_eq!(new_version(pre), Some("0.3.12"));
            assert_eq!(
                conflict(pre),
                Some(&explained(
                    "0.3.13",
                    &["gpui-base 0.10.0 requires gpui-pre =0.3.12"]
                ))
            );
        } else {
            assert_eq!(new_version(pre), Some("0.3.13"));
            assert_eq!(conflict(pre), None);
        }
        project.cargo_ok(&["update"]);
    }
}

/// 同じ crate を単位の複数のメンバーで宣言していれば、互換の系列ごとに 1 版の規則で
/// それらの要求も同時に満たす。依存元の辺が無くても、固定した宣言と食い違う更新は据え置く
#[tokio::test]
async fn declarations_of_one_crate_in_a_workspace_agree() {
    let registry = registry();
    let project = TestProject::new(
        &registry,
        "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n",
    );
    for (member, requirement) in [("a", "=1.0.0"), ("b", "1.0")] {
        project.write(
            &format!("crates/{member}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{member}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\nsolo = \"{requirement}\"\n"
            ),
        );
        project.write(&format!("crates/{member}/src/lib.rs"), "");
    }
    // 固定した宣言 (a) は --include-pinned が無いので更新しない
    let orchestrator = orchestrator(&registry, project.path(), &[]).await;
    let (result, _) = run(&orchestrator, project.path()).await;
    let held = outcome(&result, "b/Cargo.toml", "solo");
    assert_eq!(new_version(held), None);
    // 説明のパスは OS によらず `/` でつなぐ
    assert_eq!(
        conflict(held),
        Some(&explained(
            "1.1.0",
            &["crates/a/Cargo.toml declares solo =1.0.0"]
        ))
    );
    assert!(
        project
            .read("crates/b/Cargo.toml")
            .contains("solo = \"1.0\"")
    );
    project.cargo_ok(&["update"]);
    assert_eq!(project.locked_versions("solo"), ["1.0.0"]);
}

/// 直接依存どうしに辺も、上限のある同じ crate の宣言も無ければ、Cargo に workspace を
/// 問い合わせない (dry-run と通常の実行で `cargo locate-project` を起動しない)
#[tokio::test]
async fn unrelated_updates_do_not_ask_cargo_for_the_workspace() {
    let registry = registry();
    let project = TestProject::new(
        &registry,
        &package("solo = \"1.0.0\"\ngpui-pre = \"0.3.9\"\n"),
    );
    let orchestrator = orchestrator(&registry, project.path(), &["--dry-run"]).await;
    let (result, resolver) = run(&orchestrator, project.path()).await;
    assert_eq!(result.summary.total_updates(), 2);
    assert!(resolver.calls.lock().unwrap().is_empty());
}
