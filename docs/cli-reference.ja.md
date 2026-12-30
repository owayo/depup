# コマンドラインリファレンス

depup の構文、すべてのオプション、使用例、出力形式と終了コードをまとめています。更新先のバージョンの選び方は[使い方ガイド](usage.ja.md)で説明しています。

## 基本構文

```bash
depup [OPTIONS] [PATH]
```

`PATH` には処理するディレクトリを指定します（省略時はカレントディレクトリ）。`--cd` を指定した場合は、先にそのディレクトリへ移動してから `PATH` を解釈します。パスが存在しない場合やファイルを指定した場合は、標準エラー出力に理由を表示し、標準出力には何も書かずに終了コード 1 を返します。`--github-actions` でワークフローを更新する場合は、`.github` を含むプロジェクトのルートを指定します。

## オプション

| オプション | 短縮形 | 説明 |
|-----------|-------|------|
| `--cd <DIR>` | `-C` | 指定したディレクトリに移動してから実行 |
| `--dry-run` | `-n` | ファイルを変更せずに更新内容を表示 |
| `--verbose` | | 詳細出力を有効化 |
| `--quiet` | `-q` | 最小限の出力 |
| `--audit-lock` | | Cargo・npm・pnpm の既存の版を OSV で監査する。更新は行わない。`--python-group` とは併用できない。 |
| `--node` | | Node.js の依存関係のみ更新 |
| `--python` | | Python の依存関係のみ更新 |
| `--python-group <PATH>` | | Python を選択し、更新範囲を[依存グループまたはセクション 1 つ](ecosystems.ja.md#python)に絞る（例 `dependency-groups.dev`） |
| `--rust` | | Rust の依存関係のみ更新 |
| `--go` | | Go の依存関係のみ更新 |
| `--ruby` | | Ruby の依存関係のみ更新 |
| `--php` | | PHP の依存関係のみ更新 |
| `--java` | | Java の依存関係のみ更新 |
| `--nuget` | | [NuGet の依存関係](ecosystems.ja.md#nuget)のみ更新 |
| `--swift` | | Swift の依存関係のみ更新 |
| `--mise` | | mise（mise.toml / .tool-versions）のツールバージョンのみ更新 |
| `--github-actions` | | [GitHub Actions](ecosystems.ja.md#github-actions) の `uses` と、ジョブやサービスで使う Docker Hub の公開イメージを固定・更新。`--only` と `--exclude` には `owner/repo` またはタグとダイジェストを除いたイメージ名を指定。言語フィルター・`--submodules`・`--install` とは併用不可 |
| `--submodules` | | [Git サブモジュール](ecosystems.ja.md#git-サブモジュール)だけを age に従って更新。OSV は対象外。`--only` と `--exclude` にはリポジトリルートからの相対パスを指定。言語フィルター・`--install` とは併用不可 |
| `--submodule-tags` | | `--submodules` と併用し、age と明示した `--max-change` を満たすリモートタグのうち版番号が最大のものを選択。該当するタグがなければスキップ |
| `--exclude <PKG>` | | 指定したパッケージを除外（複数指定可） |
| `--only <PKG>` | | 指定したパッケージのみ更新（複数指定可） |
| `--include-pinned` | | 固定指定も更新対象に含める |
| `--age <DURATION>` | | 公開からの最小経過期間（例: `2w`、`10d`、`1m`）。グローバル設定を上書き |
| `--no-age` | | この実行に限り depup の既定とグローバル設定の待機期間を無効化。[プロジェクトの設定と uv・mise の一部の制約](usage.ja.md#age-フィルター)は引き続き適用 |
| `--osv` | | OSV.dev で照会し、既知の脆弱性がない版を優先。既存の脆弱性を修正できる更新は、脆弱性が残る場合も条件付きで許可（デフォルトで有効） |
| `--no-osv` | | この実行に限り OSV の脆弱性チェックを無効化（グローバル設定とデフォルトを上書き） |
| `--no-osv-risk-tradeoff` | | この実行では、既存の脆弱性を修正できる場合でも、既知の脆弱性が残る候補をすべて除外 |
| `--max-change <LEVEL>` | | 更新幅の上限を `patch`、`minor`、`major` から選択。既定は `major`。`--github-actions` では `major` を明示した場合のみメジャー更新を許可 |
| `--json` | | JSON 形式で出力 |
| `--diff` | | 変更内容を diff 形式で表示 |
| `--install` | | 更新後にパッケージマネージャーの install を実行 |
| `--refresh-lock` | | pnpm/Cargo の間接依存を含め lock を再解決。`--install` が必須。`--only`・`--exclude`・`--max-change`（グローバル設定を含む）とは併用不可 |
| `--version` | `-V` | バージョンを表示 |
| `--help` | `-h` | ヘルプを表示 |

`--only` と `--exclude` の両方を指定した場合は、`--only` が優先されます。`--only` で明示したパッケージは、同じ名前を `--exclude` に指定していても更新対象に残ります。

`--github-actions --json` の `github_actions` には、ワークフローとアクション定義のファイルごとに `path` と `actions` がパスの順で入ります。各参照には `line`、`action`、`status` が付きます。`uses` の更新時は元の参照 `from`、コミット SHA `to`、タグ `reference` を出力します。イメージには `image_field`（`container` または `image`）が付き、更新時は `from` と `to` にイメージ参照全体、`reference` にタグが入ります。スキップ時は `reason`、失敗時は `error` を出力します。ファイルの読み書きや API のエラーがあれば終了コードは `2` です。

サブモジュールモードの `--json` は `submodules` に結果を出力します。各項目には `path` と `status` が入ります。更新には完全なコミット ID の `from` と `to`、および Git の `reference` が付きます。スキップには `reason`、失敗には `error` が入り、失敗があれば終了コードは `2` です。事前確認であるかどうかは `dry_run` で判別できます。

## 使用例

```bash
# すべての更新内容をプレビュー
depup -n

# lodash と typescript のみ更新
depup --only lodash --only typescript

# react を更新対象から除外
depup --exclude react

# 同じパッケージを exclude に指定しても only が優先される
depup --only lodash --exclude lodash

# 待機期間を 2 週間に設定（プロジェクトの指定がそれより長ければそちらを優先）
depup --age 2w

# Node.js の依存関係のみ更新
depup --node

# Python と Rust のみ更新
depup --python --rust

# Python の dev グループにある httpx だけを更新
depup --python-group dependency-groups.dev --only httpx

# client のオプション依存にある httpx のパッチ更新をプレビュー
depup --python-group project.optional-dependencies.client --only httpx --max-change patch -n

# Java（Gradle）の依存関係のみ更新
depup --java

# Swift（Package.swift）の依存関係のみ更新
depup --swift

# mise（mise.toml / .tool-versions）のツールバージョンのみ更新
depup --mise

# GitHub Actions で待機期間を満たすメジャー更新も許可
depup --github-actions --max-change major

# CI/CD 向けに JSON で出力
depup --json

# 更新後に npm install などを実行
depup --node --install

# 別のディレクトリで実行
depup --cd ./projects/myapp -n
```

## 出力と終了コード

### 進捗表示

<p align="center">
  <img src="images/scanning.png" alt="depup のスキャン中の表示">
</p>

### テキスト出力（デフォルト）

| 表示 | 意味 |
|---|---|
| `🔧` | 開発依存（devDependencies など） |
| `(yyyy/mm/dd HH:MM)` または `(release date unknown)` | 公開日時、または日時が不明であること |
| `[major]` / `[minor]` / `[patch]` | 変更の種類 |

- `✓ OSV` は、OSV に既知の脆弱性がない版に付きます。脆弱性が残る候補には付かず、通常表示では修正・新規・残存の件数と、既知の脆弱性が残る旨を示します。`--verbose` では脆弱性IDと重大度も表示します。取り消した候補は、復元が完了した場合に限り `candidate not applied`（未適用）と示し、復元未完了ならインストール状態は未確認と表示します。JSON の `osv_risk_tradeoff` には `baseline_versions`、`candidate_versions`、`fixed`、`introduced`、`retained` を残し、問題ごとの `ids` と `severity` も保持します。通常の `↳ OSV:` 行は除外した候補の件数を示し、`--verbose` の `↳ OSV skipped:` 行では版と脆弱性IDを表示します。
- OSV で更新可能な版をすべて除外した場合、理由は `no eligible update without known vulnerabilities` です。通常出力にもマニフェストの比較基準の脆弱性を示し、age 待ちの安全な版を確認できた場合は、その版と待機終了日時を付けます。JSON には `--verbose` がなくても該当のスキップを出し、理由を `known_vulnerabilities`、詳細を `osv` オブジェクトに記録します。Cargo の age 差し戻しでも、最終 lockfile に残った差し戻し先に脆弱性があれば通知します。これらの通知で終了コードは変わりません。
- Cargo の workspace の要求が、depup が最初に選んだ版を外した場合は、更新の行の後に `↳ Cargo requirements exclude <VERSION> (<REQUIREMENTS>)` と表示します。`<REQUIREMENTS>` は衝突した要求を `;` で区切った一覧です。この理由で今の版に据え置いた依存は、`--verbose` がなくても `<NAME> remains at <VERSION>: Cargo requirements exclude ...` と示します。JSON では、該当する更新に `candidate` と `requirements` を持つ `cargo_requirement` オブジェクトを付け、据え置いた依存は `--verbose` がなくても理由 `cargo_requirement` で `skips` に出します。[直接依存どうしの要求](ecosystems.ja.md#直接依存どうしの要求)を参照してください。
- スキップした依存の件数は、マニフェストの見出し（`— N updates, M skips`）と Summary に表示します。更新が 0 件のマニフェストでは、理由ごとの件数も表示します。
- 失敗した更新は更新の件数に入りません。見出しは `— N updates, K failed, M skips` になり、Summary に `K package(s) failed to update` の行が加わります。通常のテキスト出力では、同じマニフェスト内の同じ失敗理由を `Failure #N (K packages)` として更新一覧の前に一度だけ表示します。理由や脆弱性IDは省略せず、空白の位置で可能な限り100文字以内に折り返します。各行は `✗ failed: #N`（色なしでは `[failed: #N]`）で理由を参照します。同じ理由の行は先頭3件を表示し、残りの件数と `--verbose` の案内を付けます。個別のOSV診断やage免除の説明が付く行は省略しません。単発の失敗は、改行や連続する空白をまとめて理由を行末に表示します。
- `--verbose` では、失敗した更新の全件と理由を各行に表示します。JSON にも全件と元の理由が残ります。
- install や lock 検証の失敗でまとめて取り消した更新は、テキストでは `canceled` と数え、個別の書き込み失敗と分けます。標準エラー出力の復元報告に、原因・対象範囲・復元または保持したファイル・復元結果・次の操作をまとめます。通常表示はその報告を参照し、原因や取り消したパッケージの全件を繰り返しません。`--verbose` では取り消した更新の全件と理由も表示します。インストール成果物は残るため、復元が不完全な場合はパッケージマネージャーを動かす前に手動で確認してください。互換性のため、JSON と diff の `failed` には従来どおり取り消しを含め、終了コードも維持します。
- `--verbose` を付けると、スキップした依存を理由ごとに一覧し、Summary にも理由別・言語別の内訳を付けます。
- `latest` と `newer than --age` のスキップ一覧には、確認できた現在版自身の公開日を付けます。日付不明、wildcard・prefix の浮動指定の場合は日付を付けません。`newer than --age` は、現在版が適用される age より新しく、公開者の免除にも該当しないことを示します。依存を古い版へ差し戻す表示ではありません。
- `Errors:` には終了コードに影響するエラーを表示します。OSV の照会失敗や最終lockの許可済みトレードオフは `Warnings:`、脆弱な候補を外した通知は `Notices:` に分けます。通常表示では候補除外の件数をまとめ、`--verbose` で版と脆弱性IDを表示します。通常のテキスト出力では、途中のOSV診断を最終結果にまとめます。quiet・diff・JSON・verbose では標準エラー出力の診断を維持します。JSON では従来どおり `errors` 配列にOSVの診断も保持します。

### JSON 出力

待機期間の例外を使った更新や GitHub Actions の参照には、`identity` と `evidence` を含む `age_exemption` が付きます。ロックの例外はトップレベルの `lock_age_exemptions` 配列に `name`、`version`、`age_exemption` を記録します。該当しなければ省略します。所有者で許可した場合は `evidence` が `registry_owners`、`identity` が `pypi:owayo` のようになります。[配布元ごとの設定](configuration.ja.md#配布元ごとにオーナーやパッケージを信頼する)も参照してください。

`--refresh-lock` では、`lock_refreshes` に各 lock の `directory`、`language`、`status`（`completed`・`failed`・`unsupported`）、`changed`、`error` を出します。`changed` は、採用された再解決で lock が変わったかを示します。外部編集で復元できなかった場合も、失敗した再解決では `false` です。対象がなければ `language` は `null` になります。事前検査で止めた pnpm の範囲（既存の lockfile が age を満たさない場合など）は再解決せず、`failed` として `error` に止めた理由を出します。直接依存の件数には足しません。Cargo で実行前からある版だけが age を満たさない場合は、再解決が `completed` でも終了コードは 2 です。検証と復元の条件は[ロックファイルの再解決](usage.ja.md#ロックファイルの再解決--install---refresh-lock)を参照してください。

`--json --install` は、install の復元と age 監査が終わってから JSON を 1 回だけ出力して flush します。install が失敗しても JSON を出します。失敗したプロジェクトの取り消した更新は、復元の競合や lock だけを変える Git 更新も含め、理由付きで `updates` から `failed` に移ります。独立したプロジェクトの成功は `updates` に残ります。復元の詳細とコピーの保存先は標準エラー出力に出します。

install 後の age 監査の失敗は、実行前から lock にある版だけが違反した場合も `lock_age_failures` に出します。各要素には `directory`、`language`（`rust` または `node`）、対象の `packages`（`name`、`version`、`reason`）、lock 全体の問題を示す `problems`、Cargo の監査で時間内に確認できなかった件数 `unchecked` が入ります。監査の失敗がなければこのフィールドは出ません。`summary.failed` は引き続き直接依存の更新失敗を数えます。テキスト出力では `--quiet` でも、対象ごとに `Lock age audit failed` を表示します。

```bash
depup --json
```

```json
{
  "dry_run": false,
  "summary": {
    "updates": 1,
    "failed": 1,
    "skips": 1
  },
  "manifests": [
    {
      "path": "./package.json",
      "language": "Node.js",
      "updates": [
        {
          "name": "lodash",
          "kind": "registry",
          "from": "4.17.20",
          "to": "4.17.21",
          "dev": false
        }
      ],
      "failed": [
        {
          "name": "react",
          "kind": "registry",
          "from": "18.0.0",
          "to": "19.2.0",
          "dev": false,
          "error": "Refusing to update ambiguous dependency 'react' because it has multiple declarations or a shared version target"
        }
      ]
    }
  ],
  "errors": [
    "Failed to write ./package.json: Refusing to update ambiguous dependency 'react' because it has multiple declarations or a shared version target"
  ]
}
```

`summary.updates` と各マニフェストの `updates` に入るのは、書き込めた更新（`--dry-run` では書き込める見込みの更新）だけです。書き込めなかった更新は `summary.failed` に数え、マニフェストの `failed` 配列に入れて、理由を `error` に入れます。git 依存は `"kind": "git"` になり、`source`（認証情報を伏せたリポジトリの URL）と `reference` が加わります。`--verbose` を付けると、各マニフェストに `skips` が、`summary` に `by_language` が加わります。

Cargo の Git 依存で固定したハッシュが新しすぎる場合、日時を確認できない場合、または待機期間を免除した場合は、通常の JSON にも `skips` の該当項目が出ます。例外を使うと `age_exemption` が付き、lock 監査では `version` に `git#<SHA>` が入ります。

verbose のスキップ要素は、確認できた現在版が適用される age より新しく、更新先が選ばれていない場合に `reason: "current_version_too_recent"` を使います。他のフィルターやエラーの理由は維持します。この age のケースは従来の `already_latest` から変わり、デフォルトや設定由来の age にも適用されます。スキップの `released_at` は、条件を満たす最新候補ではなく現在版自身の公開日です。日付が不明、または指定が 1 つのリリースを特定しない場合は省略します。

```json
{
  "name": "library",
  "version": "2.0.0",
  "reason": "current_version_too_recent",
  "released_at": "2024-05-30T12:00:00+00:00"
}
```

理由を選ぶ条件と、その他のスキップ理由は[更新されないとき](usage.ja.md#更新されないとき)を参照してください。

### diff 出力

```bash
depup --diff
```

```diff
--- a/./package.json
+++ b/./package.json
@@ lodash @@
-  "lodash": "^4.17.20"
+  "lodash": "^4.17.21"

# 1 package(s) would be updated, 1 failed
```

書き込めなかった更新の hunk は出しません。最後の行の件数はテキスト・JSON の出力と同じ数え方で、書き込めなかった更新があるときだけ `, K failed` を付けます。

### 終了コード

| コード | 意味 |
|--------|------|
| `0` | 失敗なし。更新がなかった場合、ドライラン、診断が候補の OSV の通知・警告（フォールバック、許可したトレードオフ、問い合わせの失敗）だけの場合も含む。最終 lock 検証の残存脆弱性は後述の例外 |
| `1` | パッケージマネージャーの install が失敗した・準備できなかった（復元が終わったかどうかによらない）、`--cd` でディレクトリを移動できなかった、`PATH` が存在しないかディレクトリでなかった、または depup 自体が動作を続けられなかった（HTTP クライアントの初期化や、結果・復元の報告の出力に失敗した場合など） |
| `2` | 処理の一部が失敗した。マニフェストの読み込み・解析・書き込みの失敗（書き込み先が曖昧なための拒否を含む）、レジストリからの取得の失敗、Rust または Node の lock の age 監査で違反・未確認が残る場合（lock の読み込み失敗や時間切れを含む）が該当する。`--install` で、この実行で入った版が監査を通らずに単位を実行前へ戻した場合も、一部のファイルを手動復旧に残したときを含めて `2` になる。コマンドライン引数の誤りも `2` になる |

終了コード 2 になる失敗が起きても、処理は止まりません。取得に失敗した依存はスキップし、読み込みや解析に失敗したマニフェストは処理から外して、それ以外の書き込みや install は続けます。ファイルの保存に失敗した場合は、元の内容のまま残ります。マニフェストの一部の更新だけを書き込めなかった場合（書き込み先が曖昧なための拒否など）は、残りの更新を保存します。どちらの場合も、書き込めなかった更新は失敗として表示し、`--install` を実行する理由にもしません。`--install` で、この実行で lock に入った版が age 監査を通らなかった場合は、その install 単位のマニフェストと lockfile を実行前の状態へ戻し、更新を失敗として表示します（[最終の lockfile が age 監査を通らなかったとき](usage.ja.md#最終の-lockfile-が-age-監査を通らなかったとき)）。`1` と `2` の両方に当てはまる場合は `1` になります。

最終 OSV lock 検証で、変更されたパッケージに実行前の脆弱版と新しく入った安全な版が共存するときは、更新を保持して終了コード 2 にします。警告には影響する実行前の版だけを示し、pnpm／Cargo の `--install --refresh-lock` による再解決を案内します。許可された重大度の入れ替えや候補照会の警告は従来どおり終了コードを変えません。JSON の `errors` 配列にも警告文を残します。

| 終了コードを変えない状況 | depup の動作 |
|---|---|
| Cargo の git 依存で `git ls-remote` が失敗した | その依存をスキップします |
| レジストリが使えるバージョンを 1 つも返さなかった | `fetch failed: no versions available` と表示します |
| `mise` コマンドがない | 警告を表示して mise の設定ファイルを読み飛ばします |

「更新がある」ことを示す専用の終了コードはないため、CI で結果を調べるには `--json` を使ってください。

終了コードが 0 以外のときは、`--quiet`、`--diff`、`--json` を含むすべての出力形式で、標準エラー出力に理由を表示します。処理中のエラーは、標準出力でも通常のテキスト出力の `Errors:` 欄と JSON 出力の `errors` 配列で確認できます。`--quiet` のテキスト出力と `--diff` の標準出力では一覧を省略します。

## ロックファイルの監査

`depup --audit-lock [PATH] --json` は、Cargo.lock の crates.io の版と、npm の lock 形式 2・3、pnpm の公開 npm の解決版を、パッケージ名と版の組ごとに一度だけ調べます。対応する lock がなければ、直接依存に書かれた基準版（完全な SemVer）を使います。範囲指定の基準版は実際にインストールした版と異なることがあります。

JSON の `checked` は照会に成功した版の数、`findings` は勧告の一覧、`errors` は監査できなかった理由です。勧告 ID または別名が `MAL-` で始まるときは `malware: true` と表示します。マルウェアの検出または監査エラーで終了コード 2、それ以外は 0 です。テキストと JSON のどちらでも、監査エラーとマルウェアを検出したパッケージは標準エラー出力に表示します。更新や `--install` とは別に実行してください。

通常の更新の JSON には宣言名 `manifest_name`、公開日時 `released_at`、OSV を確認できたかを示す `osv_checked`、除外した候補 `osv_skipped` が含まれます。`diagnostics` では警告とエラーを区別できます。

Cargo の勧告では、依存グラフから特定した直接依存を `via` に表示します。`reported_fixes` は勧告ごとに記載された現行版より新しい修正版です。導入前にプロジェクトの制約を確認してください。
