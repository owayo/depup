//! Local, deterministic workloads for depup's manifest and selection paths.
//! Run with mise exec -- cargo run --locked --release --example phase_bench
use chrono::{DateTime, TimeDelta};
use clap::Parser;
use depup::cli::CliArgs;
use depup::domain::{
    ChangeLevel, Dependency, Language, ManifestUpdateResult, UpdateResult, UpdateSummary,
    VersionSpec, VersionSpecKind,
};
use depup::install::InstallPlan;
use depup::manifest::{GradleParser, ManifestParser, MiseParser};
use depup::orchestrator::{Orchestrator, OrchestratorResult};
use depup::update::{UpdateFilter, UpdateJudge, VersionInfo};
use std::{
    fs,
    hint::black_box,
    time::{Duration, Instant},
};

fn measure<T>(case: &str, n: usize, iterations: usize, run: impl Fn() -> T) {
    for _ in 0..2 {
        black_box(run());
    }
    for sample in 1..=5 {
        let start = Instant::now();
        for _ in 0..iterations {
            black_box(run());
        }
        println!(
            "{case},{n},{sample},{iterations},{}",
            start.elapsed().as_nanos() / iterations as u128
        );
    }
}

fn python(n: usize) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut args = CliArgs::parse_from(["depup", "--install"]);
    args.path = root.to_owned();
    let app = Orchestrator::new(args).unwrap();
    let mut summary = UpdateSummary::new(false);
    let mut dirs = Vec::new();
    let mut config = String::new();
    for i in 0..n {
        let dir = root.join(format!("app{i:03}"));
        config.push_str(&format!("app{i:03}\n"));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("pyproject.toml");
        fs::write(
            &path,
            "[project]\nname='app'\nversion='1.0.0'\ndependencies=['pkg>=1.0.0']\n",
        )
        .unwrap();
        let mut manifest = ManifestUpdateResult::new(path, Language::Python);
        let spec = VersionSpec::new(VersionSpecKind::Range, ">=1.0.0", "1.0.0");
        manifest.add_result(UpdateResult::update(
            Dependency::production("pkg", spec, Language::Python),
            "1.1.0",
        ));
        summary.add_manifest(manifest);
        dirs.push(dir);
    }
    fs::write(root.join(".depup"), config).unwrap();
    let result = OrchestratorResult {
        summary,
        write_results: vec![],
        errors: vec![],
    };
    let dirs = Some(dirs);
    let run = || InstallPlan::new(&app, &result, &dirs, root);
    let plan = run();
    assert_eq!(plan.jobs.len(), n);
    assert!(
        plan.jobs
            .iter()
            .all(|job| job.manifests == [job.directory.join("pyproject.toml")])
    );
    measure("python-plan", n, 1, run);
}

fn main() {
    println!("case,n,sample,iterations,ns_per_operation");
    for n in [10, 100, 500] {
        let mut input = String::from("[tools]\n");
        for i in 0..n {
            input.push_str(&format!("tool{i:04} = \"1.0.0\"\n"));
        }
        let run = || MiseParser.parse(black_box(&input)).unwrap();
        let dependencies = run();
        assert_eq!(dependencies.len(), n);
        for (i, dep) in dependencies.iter().enumerate() {
            assert_eq!(dep.name, format!("tool{i:04}"));
            assert_eq!(dep.version(), "1.0.0");
        }
        measure("mise-parse", n, if n > 100 { 1 } else { 10 }, run);
    }
    for n in [1, 100] {
        let mut input = String::from("dependencies {\n");
        for i in 0..n {
            input.push_str(&format!("    implementation(\"g:lib{i}:1.0.0\")\n"));
        }
        input.push_str("}\n");
        let name = format!("g:lib{}", n - 1);
        let run = || {
            GradleParser
                .update_version(black_box(&input), &name, "1.1.0")
                .unwrap()
        };
        assert_eq!(
            run(),
            input.replace(&format!("{name}:1.0.0"), &format!("{name}:1.1.0"))
        );
        measure("gradle-update", n, 10, run);
    }
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let dep = Dependency::production(
        "pkg",
        VersionSpec::new(VersionSpecKind::Caret, "^1.0.0", "1.0.0").with_prefix("^"),
        Language::Node,
    );
    for n in [100, 1000] {
        let versions: Vec<_> = (0..n)
            .map(|i| VersionInfo::new(format!("1.0.{i}"), now - TimeDelta::days(14)))
            .collect();
        for (case, limit) in [
            ("judge-none", None),
            ("judge-major", Some(ChangeLevel::Major)),
            ("judge-patch", Some(ChangeLevel::Patch)),
        ] {
            let mut filter = UpdateFilter::new().with_min_age(Duration::from_secs(604800));
            filter.max_change = limit;
            let judge = UpdateJudge::with_time(filter, now);
            let run = || judge.judge(&dep, black_box(&versions));
            assert!(
                matches!(run(),UpdateResult::Update{new_version,..} if new_version==format!("1.0.{}",n-1))
            );
            measure(case, n, 20, run);
        }
    }
    for n in [5, 20, 50] {
        python(n);
    }
}
