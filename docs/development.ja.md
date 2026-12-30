# 開発

[README](../README.ja.md) · [設計判断の記録](adr/README.md) · [脆弱性の報告](../SECURITY.md#脆弱性の報告)

## 準備と検査

<!-- standard:dev:start -->
[mise](https://mise.jdx.dev/) が必要です。ツールの版は `mise.toml` で固定しています。

```bash
make setup   # ツールチェーン (mise) と依存を取得する
make ci      # CI と同じ検査 (書き換えない)
```

| コマンド | 説明 |
|---|---|
| `make setup` | ツールチェーン (mise) と依存を取得する |
| `make build` | デバッグ版をビルドする |
| `make release` | リリース版をビルドする |
| `make run` | デバッグ版を実行する (引数は ARGS="...") |
| `make test` | テストを実行する |
| `make lint` | clippy を警告ゼロで通す |
| `make fmt` | コードを整形する (書き換える) |
| `make fmt-check` | 整形済みかを確かめる (書き換えない) |
| `make check` | 整形と静的検査 (書き換えない) |
| `make ci` | CI と同じ検査 (書き換えない) |
| `make install` | リリース版を INSTALL_PATH (既定 /usr/local/bin) に入れる |
| `make uninstall` | INSTALL_PATH から取り除く |
| `make clean` | ビルド成果物を消す |

`make` でターゲットの一覧を表示します。リリースは GitHub Actions で行います (**Actions → Release → Run workflow**)。
<!-- standard:dev:end -->

[JSON](../benchmarks/json-manifest/README.ja.md) と [Cargo](../benchmarks/cargo-manifest/README.ja.md) の測定記録には、メモリ上でマニフェストを更新したときの所要時間、メモリ確保回数、生データを掲載しています。

## 検査と CI

CI は `main` への push と `main` に向けたプルリクエストで動きます。変更が `docs/**`、`README.md`、`README.*.md` に限られる場合は省略します。任意のブランチで検査するには **Actions → CI → Run workflow** を開いてください。

Ubuntu の `quality` ジョブは `make setup` と `make ci` を実行します。手元の `make ci` と同じく、整形を確認し、Clippy と全テストを実行します。

検査に通ると、`build` ジョブで配布用の 6 ターゲットをビルドします。macOS では [Ubuntu と同じ検査と Apple Silicon 向けのビルドを 1 ジョブにまとめます](adr/0002-macos-ci.md)。Windows ではビルドの前に `cargo test --locked --no-fail-fast` を実行します。リリースの試行ではビルドを省きます。

両方の CI ジョブで `cache-bin: false` を指定し、Cargo の依存とビルド結果をキャッシュします。`~/.cargo/bin` を復元すると mise が使う rustup を上書きし、macOS で SIGKILL されることがあるため、ここは対象から外しています。

mise を使わずに `PATH` 上のツールで動かす場合は `SYSTEM_TOOLS=1` を付けてください。その場合、版が CI と一致する保証はありません。

Windows では、レシピが POSIX シェルを使うため `make` のターゲットを Git Bash で実行します。PowerShell から同じツールチェーンで検査するには、次のコマンドを使います。

```powershell
mise install
mise exec -- cargo fetch --locked
mise exec -- cargo fmt --all -- --check
mise exec -- cargo clippy --locked --all-targets -- -D warnings
mise exec -- cargo test --locked
```

## テスト用のターゲット

`make test` のほかに、テストスイートを 1 つだけ実行するターゲットがあります。

| コマンド | 説明 |
|---|---|
| `make test-e2e` | E2E テストだけを実行する |
| `make test-integration` | 統合テストだけを実行する |

## JSON マニフェストの性能計測

固定したツールチェーンで、メモリ内の更新処理を計測できます。

```bash
mise exec -- cargo run --release --locked --example manifest_update_bench -- 1000 7
```

引数は 1 サンプルの更新回数とサンプル数です。各ケースで 100 回ウォームアップしてから、更新 1 回のナノ秒と、ウォームアップ後の 1 回で要求したメモリ確保回数・バイト数を CSV に出します。時間の計測中は確保量の集計を止めます。確保バイト数には再確保の要求も含み、ピークメモリ使用量ではありません。

Node の依存 1・100・1,000 件、エスケープしたキーと CRLF、ネストした Bun catalogs、Composer の依存 1,000 件を対象に、末尾の依存を更新します。更新結果の JSON と、依存セクション外の同名キーを保持していることも検証します。ネットワークとディスクへの書き込みは含めず、マニフェストの書き換えだけを測ります。同じ入力・依存・ツールチェーン・release 設定で、ビルドやテストを並行実行せず比較してください。共通の JSON 走査と Node・Bun の依存セクション探索の所要時間・確保回数は[測定記録](../benchmarks/json-manifest/README.ja.md)にあります。

## Cargo マニフェストの性能計測

第 3 引数で Cargo のケースを選びます。

```bash
mise exec -- cargo run --release --locked --example manifest_update_bench -- 1000 7 cargo
```

ウォームアップ・時間計測・確保量の集計は JSON のケースと共通です。単純指定は依存 1・100・1,000 件、inline table・dotted key・複数行テーブルは各 100 件を測ります。3 つのテーブル形式では git tag の更新も測ります。入力は単一引用符・CRLF・最終行の改行なしとし、出力全体の一致と TOML の妥当性を確認します。測定記録と対象範囲は [benchmarks/cargo-manifest](../benchmarks/cargo-manifest/README.ja.md) にあります。

## ファイル単位の一括更新の性能計測

```bash
mise exec -- cargo run --release --locked --example manifest_update_bench -- 1000 3 writer
```

`writer` モードでは、第 1 引数にファイルごとの依存数、第 2 引数にサンプル数を指定します。この例では `package.json`、`composer.json`、`pyproject.toml` で 1・100・1,000 件を更新します。同じビルドで逐次処理と一括処理を実行し、サンプルごとに順序を入れ替えます。更新が 1 件なら、どちらのモードでも単件の処理を使います。

`apply_updates` が一時ファイルを読み込んでから保存するまでの時間と、メモリの確保回数・要求バイト数を同時に記録し、出力全体を照合します。CSV の `scans` は、依存一覧の解析と、編集位置を探すために文書全体を調べた回数の合計です。

## 解析・書き換え・版の選択・インストール計画の性能計測

```bash
mise exec -- cargo run --locked --release --example phase_bench
```

各処理の結果を検証してから時間を測ります。対象は mise のツール一覧の解析、Gradle の末尾の依存の更新、更新幅の指定を変えた Node の版の選択、独立した Python プロジェクトのインストール計画です。計測中にプロジェクトのファイルを読むのは Python だけです。ビルドやテストを同時に実行せず、変更前後の実行順を入れ替えて比べてください。[測定記録と生データ](../benchmarks/phase-costs/README.ja.md)も参照してください。

## crates.io の取得の性能計測

crates.io から版の一覧を取る時間を含め、CLI 全体の所要時間を測れます。結果はネットワークとレジストリの状態に左右されるため、変更前と変更後の release ビルドを交互に実行して比べます。

```bash
bash benchmarks/crates-io-fetch/measure.sh before ./depup-before 3 > before-a.csv
bash benchmarks/crates-io-fetch/measure.sh after ./depup-after 3 > after-a.csv
bash benchmarks/crates-io-fetch/measure.sh after ./depup-after 3 > after-b.csv
bash benchmarks/crates-io-fetch/measure.sh before ./depup-before 3 > before-b.csv
```

引数は実装名、depup の実行ファイル、入力ごとの実行回数です。入力は depup 自身の `Cargo.toml`（直接依存 22 件、既定の設定）と、依存 60 件の合成マニフェスト（`--no-osv`）で、どちらも `--dry-run` で実行します。Unix では `HOME` を一時ディレクトリに向け、利用者のグローバル設定を読ませません。測定記録は [benchmarks/crates-io-fetch](../benchmarks/crates-io-fetch/README.ja.md) にあります。

npm と PyPI の取得は `benchmarks/http-compression/measure.sh` で同じように測ります。引数も実行の順序も同じです。入力は npm と PyPI のよく使われるパッケージ各 30 件の合成マニフェストで、`--dry-run --no-osv` で実行します。HTTP の圧縮 (gzip) を有効にしたときの測定記録は [benchmarks/http-compression](../benchmarks/http-compression/README.ja.md) にあります。

既定の age と OSV の確認を有効にした依存の確認は、`benchmarks/version-check-concurrency/measure.sh` と `benchmarks/manifest-concurrency/measure.sh` で測ります。引数も実行の順序も同じで、どちらも `--dry-run` で実行します。前者は確認の並列度 (crates.io の依存 60 件、4 メンバーの Cargo workspace、npm のパッケージ 30 件)、後者はマニフェストの数 (同じ crates.io の 60 件を 1 つのマニフェストと、4 メンバー・12 メンバーの Cargo workspace に分けたもの) を比べます。測定記録は [benchmarks/version-check-concurrency](../benchmarks/version-check-concurrency/README.ja.md)・[benchmarks/manifest-concurrency](../benchmarks/manifest-concurrency/README.ja.md)・[benchmarks/osv-querybatch](../benchmarks/osv-querybatch/README.ja.md) にあります。最後の記録には、OSV の API へ `/v1/query` と `/v1/querybatch` を直接送って時間を測る `probe.py` もあります。

## リリース

リリースは GitHub Actions から行います。**Actions > Release > Run workflow** を開いて実行してください。

最初は **dry_run** にチェックを入れて試せます。次の版を計算し、同じタグがないかを確認して、`Cargo.toml` と `Cargo.lock` の変更案を表示します。コミット、タグ付け、ビルド、公開、配布は行いません。

版は `yy.m.counter` の形式です（例: `26.9.100`）。counter は毎月 100 から始まり、その月のリリースごとに 1 ずつ増えます。月の区切りは日本時間で判定します。

dry_run を付けずに実行すると、次の順に処理します。

1. `Cargo.toml` の版を上げ、`Cargo.lock` は depup 自身の項目だけを同期します（`cargo update --workspace`。依存は解決し直しません）。変更をコミットし、`v<バージョン>` のタグを付けて両方を push します。同じタグがすでにあれば、ここで止まります
2. 6 つのターゲット（Linux x86_64 と ARM64 の各 GNU 版と musl 版、macOS Apple Silicon、Windows x86_64）をビルドし、アーカイブと `SHA256SUMS-<バージョン>.txt` を添えて GitHub Release を作成します
3. tap 用の GitHub App が設定されていれば、Homebrew tap（[owayo/homebrew-depup](https://github.com/owayo/homebrew-depup)）を更新します
4. winget のトークンが設定され、`owayo.depup` が winget-pkgs に登録済みであれば、新しい版を winget-pkgs に提出します。条件を満たさないときは、この手順を飛ばします
5. 各ジョブの結果を、実行のサマリーに書き出します

[Deployments](https://github.com/owayo/depup/deployments) に **Homebrew** と **WinGet** のジョブの実行履歴が残ります。どの手順を飛ばしたかは実行のサマリーで、提出した版がマージされたかは [WinGet のマニフェスト一覧](https://github.com/microsoft/winget-pkgs/tree/master/manifests/o/owayo/depup)で確認できます。

版を上げたあとのジョブが失敗したときは、同じ実行の **Re-run failed jobs** でやり直します。**Re-run all jobs** を使うと版の計算からやり直すことになり、タグがすでにあるため途中で止まります。
