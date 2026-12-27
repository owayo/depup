//! #400: 実際の HTTP 要求を数える。通常のテストは経過時間で合否を決めない。
use super::*;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Barrier;

#[derive(Default, Debug)]
struct Traffic {
    // GitHub の解決、Docker Hub、解決後の入れ子検査を区別する。
    active: [usize; 3],
    peak: [usize; 3],
    paths: HashSet<String>,
    duplicates: usize,
}

async fn respond(socket: TcpStream, traffic: &Mutex<Traffic>, gate: Option<&Barrier>) {
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let path = line.split_whitespace().nth(1).unwrap().to_owned();
    let docker = path.starts_with("/v2/");
    let mut auth = false;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        auth |= line.to_ascii_lowercase().starts_with("authorization:");
    }
    assert_eq!(auth, !docker, "{path}");
    let service = if path.contains("/contents/") {
        2
    } else {
        usize::from(docker)
    };
    {
        let mut stats = traffic.lock().unwrap();
        stats.active[service] += 1;
        stats.peak[service] = stats.peak[service].max(stats.active[service]);
        if !stats.paths.insert(path.clone()) {
            stats.duplicates += 1;
        }
    }
    if let Some(gate) = gate {
        // タグ一覧とイメージの両方が揃うまで、どちらの応答も返さない。
        if docker || path.ends_with("/tags?per_page=100") {
            gate.wait().await;
            // 後続ファイルを変更するテストでは、書き込み後に待ち合わせを解く。
            gate.wait().await;
        }
    } else {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let body = if docker {
        NODE
    } else if path.ends_with("/tags?per_page=100") {
        r#"[{"name":"v4.10.0","commit":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}]"#
    } else if path.ends_with("/releases/tags/v4.10.0") {
        AT_LIMIT
    } else if path.contains("/contents/") {
        "runs: {using: node24, main: index.js}"
    } else if path.ends_with(SHA) {
        COMMIT
    } else {
        panic!("unexpected request {path}")
    };
    traffic.lock().unwrap().active[service] -= 1;
    let reply = format!(
        "HTTP/1.1 {JSON}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
}

async fn check(dir: &TempDir, gate: Option<&Barrier>) -> (OrchestratorResult, Traffic) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let traffic = Mutex::new(Traffic::default());
    let mut args = CliArgs::parse_from(["depup", "--github-actions"]);
    args.path = dir.path().to_owned();
    let runner = Orchestrator::new(args.clone()).unwrap();
    let (filter, _) = runner.build_filter_for(&args.path);
    let github = GitHubTagsAdapter::for_test(api.clone()).with_test_token();
    let run = run(
        &args,
        &filter,
        "2026-01-08T00:00:00Z".parse().unwrap(),
        &github,
        DockerHub::for_test(&runner.client, &api),
    );
    let result = {
        let server = stream::unfold(listener, |listener| async move {
            Some((listener.accept().await.unwrap().0, listener))
        })
        .for_each_concurrent(None, |socket| respond(socket, &traffic, gate));
        tokio::select! {
            result = run => result,
            () = server => unreachable!(),
            () = tokio::time::sleep(Duration::from_secs(10)) => panic!("stalled: {:?}",traffic.lock().unwrap()),
        }
    };
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    (result, traffic.into_inner().unwrap())
}

fn job(i: usize) -> String {
    format!("  job{i}:\n    steps:\n      - uses: o/repo{i}@v4\n")
}

#[tokio::test]
async fn separate_limits_and_shared_lookups_preserve_file_and_site_order() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..4 {
        let next = (i + 1) % 4;
        let extra = i + 4;
        let source = format!(
            "jobs:\n{}  test:\n    container: img{i}:22\n    services:\n      db:\n        image: docker.io/library/img{next}:22\n      cache:\n        image: img{extra}:22\n{}{}",
            job(i),
            job(next),
            job(extra)
        );
        write(&dir, &format!(".github/workflows/{i}.yml"), &source);
    }
    let (result, stats) = check(&dir, Some(&Barrier::new(8))).await;
    assert_eq!(stats.peak[..2], [4, 4]);
    assert_eq!(stats.duplicates, 0);
    assert_eq!(stats.paths.len(), 40);
    assert_eq!(result.summary.total_updates(), 24);
    for (i, workflow) in result.summary.github_actions.unwrap().iter().enumerate() {
        assert!(workflow.path.ends_with(format!("{i}.yml")));
        let actions = &workflow.actions;
        assert_eq!(actions.len(), 6);
        assert!(actions.windows(2).all(|pair| pair[0].line < pair[1].line));
        let output = fs::read_to_string(&workflow.path).unwrap();
        assert_eq!(output.matches(&format!("@{SHA} # v4.10.0")).count(), 3);
        assert!(output.contains(&format!("img{i}:22@{INDEX}")));
        assert!(output.contains(&format!("img{}:22@{INDEX}", i + 4)));
        assert!(output.contains(&format!("docker.io/library/img{}:22@{INDEX}", (i + 1) % 4)));
    }
}

#[tokio::test]
async fn rechecks_a_later_file_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let first = write(
        &dir,
        ".github/workflows/a.yml",
        "jobs:\n  a:\n    container: first:22\n",
    );
    let later = write(
        &dir,
        ".github/workflows/b.yml",
        "jobs:\n  b:\n    container: later:22\n",
    );
    let gate = Barrier::new(3);
    // 両方の読み取り後、先頭のファイルを適用する前に後続の内容を変更する。
    let ((result, _), ()) = tokio::join!(check(&dir, Some(&gate)), async {
        gate.wait().await;
        fs::write(&later, "# edited\n").unwrap();
        gate.wait().await;
    });
    let workflows = result.summary.github_actions.unwrap();
    assert!(matches!(
        workflows[1].actions[0].outcome,
        ReferenceOutcome::Failed { .. }
    ));
    assert_eq!(fs::read_to_string(later).unwrap(), "# edited\n");
    assert!(fs::read_to_string(first).unwrap().contains(INDEX));
}

#[tokio::test]
#[ignore = "遅延付きのローカル HTTP サーバーで #400 の3ケースを測る"]
async fn measure_workflow_lookups() {
    for (files, actions, images) in [(1, 12, 0), (12, 1, 0), (1, 0, 8)] {
        let dir = tempfile::tempdir().unwrap();
        for file in 0..files {
            let mut source = String::from("jobs:\n");
            for i in 0..actions {
                source.push_str(&job(file * actions + i));
            }
            if images > 0 {
                source.push_str("  test:\n    services:\n");
                for i in 0..images {
                    source.push_str(&format!("      s{i}:\n        image: img{i}:22\n"));
                }
            }
            write(&dir, &format!(".github/workflows/{file:02}.yml"), &source);
        }
        let start = Instant::now();
        let (result, stats) = check(&dir, None).await;
        assert_eq!(result.summary.total_updates(), files * actions + images);
        assert_eq!(stats.duplicates, 0);
        eprintln!(
            "files={files} actions/file={actions} images={images} peak={:?} requests={} duplicates={} elapsed_ms={}",
            stats.peak,
            stats.paths.len(),
            stats.duplicates,
            start.elapsed().as_millis()
        );
    }
}
