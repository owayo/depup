use super::*;
use crate::error::RegistryError;
use chrono::{DateTime, Utc};
use std::sync::atomic::{AtomicUsize, Ordering};

const COUNT: usize = 64;

fn package(name: &str, version: &str) -> String {
    format!(
        "[[package]]\nname = '{name}'\nversion = '{version}'\nsource = 'registry+https://github.com/rust-lang/crates.io-index'\n"
    )
}

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let lock: String = (0..COUNT)
        .map(|i| package(&format!("crate-{i:02}"), "1.0.0"))
        .collect();
    std::fs::write(dir.path().join("Cargo.lock"), lock).unwrap();
    dir
}

#[derive(Default)]
struct Delayed {
    active: AtomicUsize,
    peak: AtomicUsize,
    calls: AtomicUsize,
    stall: bool,
}

struct Active<'a>(&'a AtomicUsize);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl RegistryAdapter for Delayed {
    fn language(&self) -> Language {
        Language::Rust
    }

    fn registry_name(&self) -> &'static str {
        "delayed"
    }

    async fn fetch_versions(&self, _: &str) -> Result<Vec<VersionInfo>, RegistryError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        let _guard = Active(&self.active);
        self.peak.fetch_max(active, Ordering::SeqCst);
        if self.stall {
            std::future::pending().await
        } else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(vec![VersionInfo::new("1.0.0", DateTime::UNIX_EPOCH)])
        }
    }
}

#[derive(Default)]
struct Fixture {
    cargo: CargoCommand,
    baseline: RegistryLockEntries,
    preferred: PreferredVersions,
    exemptions: crate::update::AgeExemptions,
}

impl Fixture {
    fn input<'a>(
        &'a self,
        project_dir: &'a Path,
        adapter: &'a (dyn RegistryAdapter + Send + Sync),
    ) -> LockAgeAudit<'a> {
        LockAgeAudit {
            project_dir,
            cutoff: DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::days(1),
            exemptions: &self.exemptions,
            baseline: &self.baseline,
            preferred: &self.preferred,
            adapter,
            cargo: &self.cargo,
            budget: LOCK_AGE_AUDIT_BUDGET,
        }
    }
}

#[tokio::test]
async fn cold_pass_overlaps_eight_fetches() {
    let dir = project();
    let delayed = Delayed::default();
    let fixture = Fixture::default();
    let input = fixture.input(dir.path(), &delayed);
    let versions = VersionFetcher::new(16, 16);
    let auditor = LockAgeAuditor::new(&input, &versions, false);
    let mut state = AuditState::new(input.budget);
    let started = Instant::now();
    let pass = auditor.run_pass(&mut state, 0, false, None).await.unwrap();
    eprintln!(
        "cold pass: {:?}, peak = {}, completed = {}",
        started.elapsed(),
        delayed.peak.load(Ordering::SeqCst),
        pass.completed
    );
    assert_eq!(pass.completed, COUNT);
    assert_eq!(state.admitted.len(), COUNT);
    assert_eq!(delayed.calls.load(Ordering::SeqCst), COUNT);
    assert_eq!(delayed.peak.load(Ordering::SeqCst), 8);
    assert_eq!(delayed.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn timeout_drops_the_window_before_the_independent_final_pass() {
    let dir = project();
    let delayed = Delayed {
        stall: true,
        ..Default::default()
    };
    let fixture = Fixture::default();
    let mut input = fixture.input(dir.path(), &delayed);
    input.budget = Duration::from_millis(100);
    let versions = VersionFetcher::new(16, 3);
    let auditor = LockAgeAuditor::new(&input, &versions, false);
    let mut state = AuditState::new(input.budget);
    state.frozen_clock = true;
    let pass = auditor.run_pass(&mut state, 0, false, None).await.unwrap();
    assert!(pass.budget_exhausted);
    assert_eq!(pass.completed, 0);
    assert_eq!(delayed.calls.load(Ordering::SeqCst), 3);
    assert_eq!(delayed.active.load(Ordering::SeqCst), 0);
    let result = auditor.finalize(state, None, &mut None).await;
    assert_eq!(result.unchecked, COUNT);
    assert_eq!(delayed.calls.load(Ordering::SeqCst), 3 + 8);
    assert_eq!(delayed.active.load(Ordering::SeqCst), 0);
}

/// z-top の一覧が古く、差し戻しには API の再取得が必要。後続の a-dep が
/// 先に API の枠を取っても、順番を入れ替えずに両方の通信を完了させる。
#[derive(Default)]
struct Fallback {
    api: tokio::sync::Mutex<()>,
    calls: AtomicUsize,
    refreshes: AtomicUsize,
    stall_child: bool,
    active: AtomicUsize,
}

fn releases() -> Vec<VersionInfo> {
    let old = DateTime::<Utc>::UNIX_EPOCH;
    let young = old + chrono::Duration::days(2);
    vec![
        VersionInfo::new("1.0.0", old),
        VersionInfo::new("1.1.0", young),
        VersionInfo::new("2.0.0", old),
        VersionInfo::new("2.1.0", young),
    ]
}

#[async_trait::async_trait]
impl RegistryAdapter for Fallback {
    fn language(&self) -> Language {
        Language::Rust
    }

    fn registry_name(&self) -> &'static str {
        "fallback"
    }

    async fn fetch_versions(&self, name: &str) -> Result<Vec<VersionInfo>, RegistryError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if name == "z-top" {
            tokio::task::yield_now().await;
            return Ok(if self.stall_child { releases() } else { vec![] });
        }
        assert_eq!(name, "a-dep");
        self.active.fetch_add(1, Ordering::SeqCst);
        let _guard = Active(&self.active);
        if self.stall_child {
            return std::future::pending().await;
        }
        let _permit = self.api.lock().await;
        tokio::task::yield_now().await;
        Ok(releases())
    }

    async fn fetch_versions_including(
        &self,
        name: &str,
        required: &[String],
    ) -> Result<Vec<VersionInfo>, RegistryError> {
        assert_eq!(name, "z-top");
        assert_eq!(required, ["1.1.0"]);
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        let _permit = self.api.lock().await;
        Ok(releases())
    }
}

#[tokio::test]
async fn api_fallback_keeps_rollback_order_and_refreshes_same_name_once() {
    let dir = tempfile::tempdir().unwrap();
    let lock = package("z-top", "1.1.0")
        + "dependencies = ['a-dep']\n"
        + &package("z-top", "2.1.0")
        + &package("a-dep", "1.1.0");
    std::fs::write(dir.path().join("Cargo.lock"), lock).unwrap();
    // 単独コマンドを失敗させ、再試行のリストで実際の試行順を確認する。
    let fixture = Fixture {
        cargo: CargoCommand::new().program(dir.path().join("missing-cargo")),
        ..Default::default()
    };
    let adapter = Fallback::default();
    let mut input = fixture.input(dir.path(), &adapter);
    input.budget = Duration::from_secs(60);
    let versions = VersionFetcher::new(8, 2);
    let auditor = LockAgeAuditor::new(&input, &versions, false);
    let mut state = AuditState::new(input.budget);
    let pass = tokio::time::timeout(
        Duration::from_secs(5),
        auditor.run_pass(&mut state, 0, false, None),
    )
    .await
    .unwrap()
    .unwrap();
    let order: Vec<_> = pass
        .together
        .iter()
        .map(|c| (c.name.as_str(), c.current.as_str()))
        .collect();
    assert_eq!(
        order,
        [("z-top", "1.1.0"), ("a-dep", "1.1.0"), ("z-top", "2.1.0")]
    );
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
    assert_eq!(adapter.refreshes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn rollback_cancels_a_removed_dependency_without_waiting_for_its_date() {
    use crate::test_support::local_registry::{LocalRegistry, TestProject};

    let registry = LocalRegistry::new();
    registry
        .publish("a-dep", "1.1.0", &[])
        .publish("z-top", "1.0.0", &[])
        .publish("z-top", "1.1.0", &[("a-dep", "1")]);
    let project = TestProject::new(
        &registry,
        "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nz-top='1'\n",
    );
    project.cargo_ok(&["generate-lockfile"]);
    let mut cargo = CargoCommand::new().program(TestProject::cargo_program());
    for (key, value) in project.cargo_envs() {
        cargo = cargo.env(key, value);
    }
    let fixture = Fixture {
        cargo,
        ..Default::default()
    };
    let adapter = Fallback {
        stall_child: true,
        ..Default::default()
    };
    let input = fixture.input(project.path(), &adapter);
    let versions = VersionFetcher::new(8, 8);
    let auditor = LockAgeAuditor::new(&input, &versions, false);
    let mut state = AuditState::new(Duration::from_secs(30));
    let pass = auditor.run_pass(&mut state, 0, false, None).await.unwrap();
    assert!(!pass.budget_exhausted);
    assert_eq!(pass.completed, 2);
    assert_eq!(pass.alone_successes, 1);
    assert_eq!(project.locked_versions("z-top"), ["1.0.0"]);
    assert!(project.locked_versions("a-dep").is_empty());
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
    assert_eq!(adapter.active.load(Ordering::SeqCst), 0);
    assert_eq!(state.log.entries.len(), 1);
}
