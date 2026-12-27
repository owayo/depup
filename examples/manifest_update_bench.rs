//! マニフェスト更新の計測。既定ではネットワークとファイル I/O を除く。
//! `mise exec -- cargo run --release --locked --example manifest_update_bench -- 1000 7`
//! Cargo の各宣言形式は末尾に cargo を付けて選ぶ。
//! 1000 1 writer で 1,000 依存のうち 1・100・1,000 件の更新を保存まで 1 回ずつ測る。

use depup::domain::{Dependency, Language, ManifestUpdateResult, UpdateResult};
use depup::error::ManifestError;
use depup::manifest::{
    CargoTomlParser, ComposerJsonParser, ManifestParser, ManifestWriter, PackageJsonParser,
    PyprojectTomlParser, VersionEdits,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

struct CountingAllocator;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);

fn count_allocation(size: usize) {
    if COUNTING.load(Ordering::Relaxed) {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(size, Ordering::Relaxed);
    }
}

// 単一スレッドの計測で要求された確保量を数える。実際の確保と解放は System に任せる。
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_allocation(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_allocation(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_allocation(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn fixture(count: usize, section: &str, escaped: bool) -> (String, String) {
    let mut dependencies = serde_json::Map::new();
    let vendor = if section == "require" {
        "vendor"
    } else {
        "@vendor"
    };
    for index in 0..count {
        dependencies.insert(format!("{vendor}/pkg-{index:04}"), "^1.0.0".into());
    }
    let target = format!("{vendor}/pkg-{:04}", count - 1);
    let mut document = serde_json::json!({
        "name": "manifest-benchmark",
        "description": "日本語と { braces } と \"引用符\" を含むメタデータ",
        "overrides": { target.clone(): "^1.0.0" },
    });
    match section {
        "bun" => {
            document["workspaces"] = serde_json::json!({
                "packages": ["packages/*"],
                "catalogs": { "default": dependencies },
            })
        }
        _ => document[section] = dependencies.into(),
    }
    let mut content = serde_json::to_string_pretty(&document).unwrap();
    if escaped {
        // エスケープしたキーでも同じ依存を選び、元の綴りを保持する。
        content = content
            .replace("vendor/", "vendor\\u002f")
            .replace('\n', "\r\n");
    }
    (content, target)
}

fn positive_argument(index: usize, default: usize) -> usize {
    let value = std::env::args()
        .nth(index)
        .map(|value| value.parse::<usize>().expect("正の整数を指定してください"))
        .unwrap_or(default);
    assert!(value > 0, "正の整数を指定してください");
    value
}

fn measure(
    name: &str,
    iterations: usize,
    samples: usize,
    expected: &str,
    update: impl Fn() -> String,
) {
    for _ in 0..100 {
        black_box(update());
    }
    ALLOCATIONS.store(0, Ordering::Relaxed);
    ALLOCATED_BYTES.store(0, Ordering::Relaxed);
    COUNTING.store(true, Ordering::Relaxed);
    let measured = update();
    COUNTING.store(false, Ordering::Relaxed);
    assert_eq!(measured, expected);
    let allocations = ALLOCATIONS.load(Ordering::Relaxed);
    let allocated_bytes = ALLOCATED_BYTES.load(Ordering::Relaxed);
    for sample in 1..=samples {
        let started = Instant::now();
        for _ in 0..iterations {
            black_box(update());
        }
        let ns = started.elapsed().as_nanos() as f64 / iterations as f64;
        println!("{name},{sample},{iterations},{ns:.2},{allocations},{allocated_bytes}");
    }
}

fn cargo_cases(iterations: usize, samples: usize) {
    for (name, count, style, git) in [
        ("cargo-simple-1", 1, "simple", false),
        ("cargo-simple-100", 100, "simple", false),
        ("cargo-simple-1000", 1000, "simple", false),
        ("cargo-inline-100", 100, "inline", false),
        ("cargo-dotted-100", 100, "dotted", false),
        ("cargo-table-100", 100, "table", false),
        ("cargo-git-inline-100", 100, "inline", true),
        ("cargo-git-dotted-100", 100, "dotted", true),
        ("cargo-git-table-100", 100, "table", true),
    ] {
        let field = if git { "tag" } else { "version" };
        let old = if git { "v1.0.0" } else { "^1.0.0" };
        let new = if git { "v2.3.4" } else { "^2.3.4" };
        let target = format!("crate-{:04}", count - 1);
        let mut content = String::from("[dependencies]\r\n");
        let mut target_line = String::new();
        for index in 0..count {
            let package = format!("crate-{index:04}");
            let line = match style {
                "simple" => format!("{package} = '{old}'\r\n"),
                "inline" => {
                    let source = if git {
                        "git = 'https://example.com/repo', "
                    } else {
                        ""
                    };
                    format!("{package} = {{ {source}{field} = '{old}', features = ['std'] }}\r\n")
                }
                "dotted" => {
                    let source = if git {
                        format!("{package}.git = 'https://example.com/repo'\r\n")
                    } else {
                        String::new()
                    };
                    format!("{source}{package}.{field} = '{old}'\r\n")
                }
                "table" => {
                    let source = if git {
                        "git = 'https://example.com/repo'\r\n"
                    } else {
                        ""
                    };
                    format!(
                        "[dependencies.{package}]\r\n{source}{field} = '{old}'\r\nfeatures = ['std']\r\n"
                    )
                }
                _ => unreachable!(),
            };
            content.push_str(&line);
            if package == target {
                target_line = line;
            }
        }
        // 同名のメタデータと最終行の改行なしも、出力の完全一致で検証する。
        content.push_str(&format!("[package.metadata]\r\n{target} = '{old}'"));
        let expected = content.replacen(&target_line, &target_line.replace(old, new), 1);
        toml::from_str::<toml::Value>(&content).unwrap();
        let update = || {
            if git {
                CargoTomlParser.update_git_tag(black_box(&content), black_box(&target), "v2.3.4")
            } else {
                CargoTomlParser.update_version(black_box(&content), black_box(&target), "2.3.4")
            }
            .unwrap()
        };
        assert_eq!(update(), expected);
        toml::from_str::<toml::Value>(&expected).unwrap();
        measure(name, iterations, samples, &expected, update);
    }
}

/// 同じ入力とビルドで単件更新と一括更新を比較する。全文解析回数は依存一覧の解析と、
/// 書き換えのために文書全体から宣言位置を探した回数の合計。
struct WriterParser<'a> {
    parser: &'a dyn ManifestParser,
    batch: bool,
    scans: std::cell::Cell<usize>,
}

impl ManifestParser for WriterParser<'_> {
    fn parse(&self, content: &str) -> Result<Vec<Dependency>, ManifestError> {
        self.scans.set(self.scans.get() + 1);
        self.parser.parse(content)
    }

    fn language(&self) -> Language {
        self.parser.language()
    }

    fn update_version(
        &self,
        content: &str,
        package: &str,
        version: &str,
    ) -> Result<String, ManifestError> {
        self.scans.set(self.scans.get() + 1);
        self.parser.update_version(content, package, version)
    }

    fn version_edits(&self, content: &str, updates: &[(&str, &str)]) -> Option<Vec<VersionEdits>> {
        if !self.batch {
            return None;
        }
        self.scans.set(self.scans.get() + 1);
        self.parser.version_edits(content, updates)
    }
}

fn writer_cases(count: usize, samples: usize) {
    use std::fmt::Write;
    let dir = tempfile::tempdir().unwrap();
    println!("file,dependencies,updates,mode,sample,ns,allocations,allocated_bytes,scans");
    let formats: &[(&str, &dyn ManifestParser)] = &[
        ("package.json", &PackageJsonParser),
        ("composer.json", &ComposerJsonParser),
        ("pyproject.toml", &PyprojectTomlParser),
    ];
    for &(file, parser) in formats {
        let path = dir.path().join(file);
        let source = if parser.language() == Language::Python {
            let mut text = String::from("[project]\r\ndependencies = [\r\n");
            for index in 0..count {
                write!(text, "  'pkg-{index:04}>=1.0.0',\r\n").unwrap();
            }
            text.push_str("]\r\n");
            text
        } else {
            let section = if parser.language() == Language::Node {
                "dependencies"
            } else {
                "require"
            };
            fixture(count, section, false).0
        };
        let dependencies = parser.parse(&source).unwrap();
        assert_eq!(dependencies.len(), count);
        for changes in [1, 100, 1_000].into_iter().filter(|&n| n <= count) {
            let mut manifest = ManifestUpdateResult::new(&path, parser.language());
            for dependency in dependencies.iter().take(changes) {
                manifest.add_result(UpdateResult::update(dependency.clone(), "2.3.4"));
            }
            // JSON の overrides は依存セクションの外なので元のまま。
            let start = match parser.language() {
                Language::Node => source.find(r#""dependencies":"#).unwrap(),
                Language::Php => source.find(r#""require":"#).unwrap(),
                _ => 0,
            };
            let expected = format!(
                "{}{}",
                &source[..start],
                source[start..].replacen("1.0.0", "2.3.4", changes)
            );
            for sample in 1..=samples {
                for batch in [sample % 2 == 0, sample % 2 != 0] {
                    let measured = WriterParser {
                        parser,
                        batch,
                        scans: Default::default(),
                    };
                    std::fs::write(&path, &source).unwrap();
                    ALLOCATIONS.store(0, Ordering::Relaxed);
                    ALLOCATED_BYTES.store(0, Ordering::Relaxed);
                    COUNTING.store(true, Ordering::Relaxed);
                    let started = Instant::now();
                    let result = ManifestWriter::new(false)
                        .apply_updates(&manifest, &measured)
                        .unwrap();
                    let ns = started.elapsed().as_nanos();
                    COUNTING.store(false, Ordering::Relaxed);
                    assert_eq!(result.updates_applied, changes);
                    assert!(result.errors.is_empty());
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
                    let mode = if batch { "batch" } else { "sequential" };
                    let allocations = ALLOCATIONS.load(Ordering::Relaxed);
                    let bytes = ALLOCATED_BYTES.load(Ordering::Relaxed);
                    let scans = measured.scans.get();
                    assert_eq!(scans, if batch { 2 } else { 1 + changes });
                    println!(
                        "{file},{count},{changes},{mode},{sample},{ns},{allocations},{bytes},{scans}"
                    );
                }
            }
        }
    }
}

fn main() {
    let iterations = positive_argument(1, 1000);
    let samples = positive_argument(2, 7);
    if std::env::args().nth(3).as_deref() == Some("writer") {
        writer_cases(iterations, samples);
        return;
    }
    println!("case,sample,iterations,ns_per_update,allocations,allocated_bytes");
    if std::env::args().nth(3).as_deref() == Some("cargo") {
        cargo_cases(iterations, samples);
        return;
    }
    for (name, count, section, escaped) in [
        ("node-1", 1, "dependencies", false),
        ("node-100", 100, "dependencies", false),
        ("node-1000", 1000, "dependencies", false),
        ("node-escaped-100", 100, "dependencies", true),
        ("bun-100", 100, "bun", false),
        ("composer-1000", 1000, "require", false),
    ] {
        let parser: &dyn ManifestParser = if section == "require" {
            &ComposerJsonParser
        } else {
            &PackageJsonParser
        };
        let (content, target) = fixture(count, section, escaped);
        let old_json: serde_json::Value = serde_json::from_str(&content).unwrap();
        let mut expected_json = old_json.clone();
        if section == "bun" {
            expected_json["workspaces"]["catalogs"]["default"][&target] = "^2.3.4".into();
        } else {
            expected_json[section][&target] = "^2.3.4".into();
        }
        let expected = parser.update_version(&content, &target, "2.3.4").unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&expected).unwrap(),
            expected_json
        );
        if escaped {
            assert!(expected.contains("vendor\\u002f"));
            assert_eq!(
                expected.matches("\r\n").count(),
                content.matches("\r\n").count()
            );
        }
        let update = || {
            parser
                .update_version(black_box(&content), black_box(&target), "2.3.4")
                .unwrap()
        };
        measure(name, iterations, samples, &expected, update);
    }
}
