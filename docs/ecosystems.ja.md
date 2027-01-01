# エコシステムとモノレポ

モノレポで depup がどのディレクトリを処理するかと、エコシステムごとにどの宣言を読み取って書き換えるかをまとめた参照用のページです。

## モノレポ対応

追加で処理するディレクトリは [`.depup` ファイル](configuration.ja.md#depup-設定ファイル)に列挙します。次のワークスペースやプロジェクト構成は、depup が自動で検出します。

### pnpm ワークスペース

depup は `pnpm-workspace.yaml` を検出し、すべてのワークスペースパッケージを処理します。`packages` 配列はブロック形式（`- 'packages/*'`）とフロー形式（`packages: ['packages/*', 'apps/*']`）の両方に対応し、否定パターン（`!packages/legacy`）も扱えます。

パターンは、depup が解釈できる構文（そのままのパス、要素の中の `*`、要素全体の `**`）について pnpm と同じ規則で照合します。たとえば `!**/test/**` は、どの階層の `test` パッケージも除外します。pnpm と同じく、`*` と `**` は `.` で始まる名前に一致せず（含めるには名前を明示します）、`node_modules` と `bower_components` の下のパッケージはメンバーにしません。含めるパターンを展開できるのは `dir`、`dir/*`、`dir/**`（第 1 階層だけ）、`dir/prefix*suffix` の形だけで、ほかの形は何も足しません。解釈できない除外のパターン（`?`、文字クラス、brace、extglob、エスケープを使うもの）や、読めない `packages` があると、警告を出してワークスペースのパッケージを 1 つも更新しません。除外したパッケージを書き換えないためです。ルートの `package.json` は処理します。

pnpm の実効 override が直接依存を制御している場合、depup は設定を変更せず、理由を表示してその依存の更新をスキップします。固定版とレンジの両方が対象で、`--include-pinned` を付けても更新しません。版付きのセレクターは安全のため保護します。`parent>child` は、無関係な直接依存 `child` の更新を妨げません。スコープ付きの名前と npm alias にも対応します。設定は依存解決の単位ごとに `pnpm config get overrides --json` で一度取得するため、pnpm が必要です。コマンドの失敗や不正な出力で設定を確認できない場合は、その単位の処理を停止します。コマンドが成功し、標準エラーが空の場合は、空または空白だけの標準出力、JSON の `null`、pnpm 10.11.0 などが返す引用符なしの `undefined` を未設定として扱います。旧設定 `package.json` の `pnpm.overrides` と、Yarn 互換の `resolutions` (pnpm は override に合流させ、`pnpm.overrides` を優先します) は、実際に利用する pnpm が 11 未満の場合だけ有効とみなします。`pnpm config get overrides` はどちらも返しません。

この照会では pnpm の自動取得と版の切り替えを抑えます。旧設定が有効かどうかは `packageManager` に固定した pnpm の版で判断し、指定がない場合だけ手元の `pnpm --version` を使います。

pnpm の `--install` 後は、更新した本番・開発・任意依存が、最終 lock の該当 workspace と宣言キーで更新先以上の版に解決されたか確認します。`--refresh-lock` と `--no-age` でも確認します。解決結果の欠落・曖昧さ・不正な版・読み取り失敗はエラーです。別の alias、workspace、推移依存の版では代用しません。peerDependencies だけの要件には、ローカルへのインストールを求めません。確認に失敗した更新は通常テキスト・quiet・diff・JSON の各出力で失敗として表示し、成功件数から除いて終了コード 2 を返します。通常の install では確認用にマニフェストと lock の変更を残し、refresh では既存の復旧処理を使います。パッケージマネージャ自体の実行失敗は、従来どおり終了コード 1 です。

### Cargo ワークスペース

`[workspace] members`（`crates/*` のような glob パターンを含む）を展開し、`[workspace] exclude` に挙げられたメンバーは処理しません。

### Go ワークスペース

`go.work` の `use` ディレクティブ（単一行形式と `use ( ... )` ブロック形式の両方）を展開し、各メンバーモジュールの `go.mod` を処理します。展開しないと、ルートに `go.mod` がない構成では、各メンバーに古い依存があっても「更新なし」と報告してしまいます。

### Gradle マルチプロジェクト

`settings.gradle` / `settings.gradle.kts` の `include ':app', ':core'`（Groovy 形式と Kotlin DSL 形式の両方。`gradle init` が書く `include("app")` のように先頭の `:` を省いた形も）を展開し、各サブプロジェクトの `build.gradle` / `build.gradle.kts` と `buildSrc/` を処理します。依存宣言の大半はサブプロジェクト側にあるため、ルートのビルドファイルだけを見ていると取りこぼします。

`go.work` や `settings.gradle` から展開したパスには、`.depup` と同じ安全性の検査を適用します。絶対パス、`..` による親ディレクトリの参照、プロジェクトの外へ解決されるシンボリックリンクは拒否します。

### Tauri プロジェクト

depup は Tauri プロジェクトの `src-tauri/Cargo.toml` を自動検出します。このファイルに Cargo ワークスペースの定義があれば、プロジェクト直下から実行してもメンバーを処理します。glob パターンと `exclude` にも対応し、ルートと Tauri の両方のワークスペースから見つかったマニフェストは 1 回だけ処理します。

#### Tauri バージョン同期

Tauri プロジェクトでは、npm の `@tauri-apps/api` と Rust の `tauri` クレートのメジャー・マイナーバージョンが一致している必要があります。depup はこれらのバージョンを自動的に同期し、ビルドエラーを防ぎます。

```text
# エラー例（バージョン不一致）
Found version mismatched Tauri packages:
  tauri (v2.10.1) : @tauri-apps/api (v2.9.1)

# depup が自動的にバージョンを同期
@tauri-apps/api: 2.9.1 → 2.10.0
tauri: 2.9.0 → 2.10.1
```

depup は両方に共通するメジャー・マイナーの系列（例 `2.10.x`）を探します。同期で更新先を変えるときも、宣言ごとに範囲の上限、`--max-change`、マニフェストの公開期間の設定を守ります。OSV が有効なら変更後の候補も検査し、勧告で退けた場合は同じ系列の古いパッチ版を試します。

固定指定や明示的な除外などで通常の判定が保護されている依存が一つでもあれば、depup は同期を試みず、各依存の判定をそのまま使います。

同期を試みても共通の系列が見つからない場合、いずれかの宣言がその系列に届かない場合、または OSV で候補を確認できない場合は、組になった更新を今の版に据え置き、`held at <MAJOR.MINOR> for Tauri sync` と報告します。`@tauri-apps/cli` などほかの npm パッケージは、同じ系列ならパッチ版が違っていてもかまいません。同期で今の版より下げることはありません。

## GitHub Actions

同じリポジトリのタグ一覧を再利用し、異なるリポジトリを最大 4 件並行して確認します。固定 SHA と完全な版コメントが一致しない場合や、タグからの到達を確認できない場合は標準エラーに警告を出します。固定した外部アクションの定義も最大 32 件、深さ 3、各 256 KiB まで読み、composite action 内で SHA に固定されていない外部の `uses` を通知します。外部の定義は書き換えません。`run` のコマンド、ローカル参照、再利用可能なワークフローの中身は検査しません。

`services.<name>` の短縮形も対象です。フロー形式で後続のフィールドがあるときは SHA だけを置き換えます。アンカーや別名の参照は理由を表示して見送ります。`# 3 attempts` のようなコメントは版として扱いません。

リポジトリのルートで次のコマンドを実行します。1 行目で差分を確認し、2 行目で外部アクション、再利用可能なワークフロー、コンテナイメージを固定します。通常の依存更新では、これらのファイルに触れません。

```bash
depup --github-actions --dry-run --diff
depup --github-actions
```

対象は、指定したルートにある次のファイルです。

| ファイル | 固定する参照 |
|---|---|
| `.github/workflows/` 直下の `*.yml`、`*.yaml` | `jobs.<id>.uses`、`jobs.<id>.steps[].uses`、`parallel` 内のステップの `uses`（入れ子を含む）、[ジョブとサービスのイメージ](#ジョブとサービスのイメージ) |
| ルート直下の `action.yml`、`action.yaml` | composite action（`runs.using: composite`）の `runs.steps[].uses` |
| `.github/actions/` 以下の `action.yml`、`action.yaml` | 同上 |

対象の列挙が完了すると、最大4ファイルの参照を並行して調べます。全ファイルを合わせて GitHub と Docker Hub でそれぞれ最大4件を同時に照会し、同じリポジトリのタグ一覧や同じイメージタグの応答を再利用します。結果はファイルと参照の順に表示し、書き込む直前に元のファイルが変わっていないことを確認します。

たとえば `actions/checkout@v4` で待機期間を満たす最新版が `v4.4.0` なら、次のように書き換えます。

```yaml
- uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262 # v4.4.0
```

次回も同じコマンドで SHA と版コメントを更新できます。固定済みの SHA は番号付きタグと照合し、タグが移動した場合は版コメントから系列を判断します。版が分からない SHA、メジャーが食い違う参照、ローカルアクション、`uses: docker://...`、ブランチ、式はそのまま残します。

- 既定では同じメジャー内で更新します。`depup --github-actions --max-change major` を実行したときだけ、新しいメジャーも候補にします。グローバル設定の `max_change = "major"` だけではメジャーを更新しません。`--max-change patch` で同じマイナー内に絞れます。
- 固定済みの SHA に複数のマイナー系列のタグがあるときは、`# v4.1.0` のようにタグと一致する版コメントで現在の系列を決めます。更新幅が `patch` で系列を特定できない場合は、その参照をスキップします。
- `--max-change patch` またはグローバル設定の `max_change = "patch"` を使うと、`v4` や `v4.3` などの浮動タグと同じコミットを指す 3 桁のタグで現在版を確かめます。たとえば現在版が `v4.3.1` なら、`4.3` 系の `v4.3.1` 以降だけが候補です。該当する版を 1 つに絞れなければ、理由を示してその参照をスキップします。
- `--only actions/checkout` や `--exclude actions/checkout` で、サブディレクトリ内のアクションも含めてリポジトリ単位で絞り込めます。
- `.github/actions/` はサブディレクトリもたどります。`node_modules`、`vendor`、入れ子の Git 作業ツリー（サブモジュールなど）には入りません。`--verbose` を付けると、調べたファイルを `Checking: <パス>` の形で表示します。
- `uses: ./path` の参照先はたどりません。`./` は実行時の作業ディレクトリが基準で、指定したルートと一致するとは限らないためです。ほかの場所にあるアクション定義は、`depup --github-actions tools/setup` のようにそのディレクトリを対象に指定します。このとき、待機期間などの設定は指定したディレクトリを基準に解決します。リポジトリのルートと同じ期間にするには `--age` で明示してください。
- 対象の場所にあるディレクトリや定義ファイルがリンクの場合と、同じディレクトリに `action.yml` と `action.yaml` の両方がある場合は、どのファイルも書き換えずに終了コード `2` で終わります。固定漏れを残したまま成功にしないためです。
- `runs.steps` があるのに `runs.using` が `composite` でない定義は書き換えず、`skipped: runs.using is not composite` と報告します。JavaScript と Docker のアクション定義には固定する参照がありません。
- 通常の [age 設定](configuration.ja.md) が適用されます。たとえば `--age 2w` では、GitHub Release の公開とコミットの両方から 2 週間以上たった版を選びます。age が有効な場合、GitHub Release の公開日 (`published_at`) が分からないタグを使うには、注釈付きでも age の例外設定が必要です。条件を満たす安定版がなければ変更しません。
- GitHub API の認証には `GITHUB_TOKEN` または `GH_TOKEN` を使えます。このモードでは OSV 照会やパッケージマネージャーの実行は行いません。

### ジョブとサービスのイメージ

Docker Hub の公開イメージを `jobs.<id>.container`、`jobs.<id>.container.image`、`jobs.<id>.services.<name>.image` で指定している場合、`depup --github-actions --dry-run --diff` で次のように差分を確認できます。例ではダイジェストを省略しています。

```diff
-container: node:22
+container: node:22@sha256:…
-image: postgres:16
+image: postgres:16@sha256:…
```

- タグを残し、毎回同じタグを照会します。複数のアーキテクチャに対応するイメージでは、インデックス全体のダイジェストを使います。ダイジェストが同じなら変更しません。タグを省略したイメージは初回に `:latest` を補い、タグがなくダイジェストだけが付いた参照はそのまま残します。
- 待機期間は Docker Hub でタグを最後に push した日時から数えます。待機期間が有効で、期間を満たさない場合や日時が不明な場合は、初回の固定も再更新も見送ります。GitHub リポジトリへの待機期間の例外や `--max-change` はイメージに適用しません。
- `--only` と `--exclude` には、ワークフローに書いた名前からタグとダイジェストを除いたものを指定します（例 `--only node`、`--exclude docker.io/library/postgres`）。
- [Docker Hub のタグ API](https://docs.docker.com/reference/api/hub/latest/operations/GetRepositoryTag/) を匿名で照会します。式、エイリアス、他のレジストリの参照は理由を表示してスキップします。API がエラーを返した場合や応答のダイジェストが不正な場合は、該当する参照を変更せず終了コード `2` を返します。

## Git サブモジュール

`--submodules` を付けると、`.gitmodules` に登録された初期化済みのサブモジュールを更新します。対象にはリポジトリのルートか、更新したいサブモジュールを含むディレクトリを指定できます。`--only` と `--exclude` にはリポジトリルートからの相対パスを渡します。`third_party/example` と `.\third_party\example\` は同じ指定です。対象ディレクトリ内のサブモジュールに一致しない値があれば、該当する指定をすべて報告し、チェックアウトを変更する前に終了コード 2 で停止します。

```bash
depup --submodules --dry-run --diff third_party
depup --submodules --only third_party/example
```

depup はサブモジュールの Git コマンドの標準入力を閉じます。`git ls-remote` と `git fetch` では、`GIT_SSH`、`GIT_SSH_COMMAND`、各サブモジュールで有効な `core.sshCommand` を尊重します。どれも指定がなければ `ssh -o ControlMaster=no -o BatchMode=yes` を使い、パスフレーズの入力やホスト鍵の確認が必要な場合は待たずに失敗します。

事前確認は `--dry-run` のときも含めて最大4件まで並行し、結果はパス順に表示します。更新時はパス、親が記録したコミット、作業ツリー、追跡先を確かめ直し、パス順に1件ずつ fetch と checkout を実行します。

既定の更新先はリモートの `HEAD` です。`.gitmodules` に `submodule.<name>.branch` があれば指定されたブランチを使い、親リポジトリのローカル Git 設定にも同じキーがあればそちらを優先します。`branch = .` は親リポジトリの現在のブランチ名を使います。[Git のサブモジュールの仕様](https://git-scm.com/docs/git-submodule)を参照してください。

サブモジュールでブランチをチェックアウトしている場合は、そのブランチのローカル設定 `branch.<name>.remote` を使います。未設定なら `origin` です。更新後に `HEAD` が切り離されても同じリモートを追跡できるよう、チェックアウトを検証した後に、更新先のコミット ID とリモート名をサブモジュールのローカル Git 設定 `depup.submoduleRemote` に保存します。`--dry-run` の場合や、リモートが `origin` だけで過去の記録がない場合は保存しません。

`HEAD` が切り離されているとき、記録が不正な場合、親が記録したコミットと一致しない場合、リモートが削除された場合はエラーになります。

`HEAD` が切り離され、記録がなく、リモートが複数ある場合は、`submodule.<name>.branch` で指定したブランチにサブモジュール側の `branch.<name>.remote` が設定されているときだけ更新します。タグモードはブランチ設定を使わないため、この場合はスキップします。追跡先を指定し直すには、親が記録したコミットを指すブランチをサブモジュールでチェックアウトし、ブランチのリモートを設定してから再実行してください。

番号付きタグを追跡するには `--submodule-tags` を加えます。1 行目で選ばれたタグと更新前後のコミット ID を確認し、2 行目で更新します。

```bash
depup --submodules --submodule-tags --only third_party/example --dry-run --diff
depup --submodules --submodule-tags --only third_party/example
```

ドットで区切った 3 つの数値を順に比較するので、`3.9.99` より `3.10.0` が優先されます。先頭に `v` または `V` が付いたタグも対象です。`2018-02-26` のようなハイフン区切りの日付や、RC や beta などの接尾辞が付いたタグは除外します。

サブモジュールごとに、接頭辞を除くと 4 桁の年で始まる番号付きタグをまとめて調べます。すべてが有効な日付なら除外し、日付として読めないものが 1 つでもあれば、系列全体を版番号として扱います。たとえば `2024.3.0` と `2024.3.12` があれば、`2024.3.12` を優先します。

軽量タグも注釈付きタグも、タグが指すコミットを使います。このモードではブランチ設定を無視し、リモートに該当するタグがなければそのサブモジュールをスキップします。

ブランチとタグのどちらにも、ドライランを含めて待機期間を適用します。既定は 1 週間です。グローバル設定の `age`、`--age`、`--no-age`、プロジェクトの最小待機期間の優先順位は通常の依存と同じです。既定では、実際のリモート URL とコミット、タグ指定時はタグも照合し、[Cargo の Git 依存と同じ日時と例外](configuration.ja.md#cargo-の-git-依存)で判定します。日時を確認できない場合とブランチの先端が新しすぎる場合はスキップします。タグが新しすぎる場合は次の版を試し、最大 20 件まで調べます。

[`submodule_tag_age_fallback = true`](configuration.ja.md#github-release-がないサブモジュールのタグ) を設定すると、GitHub Release がないタグにも待機期間を適用できます。

- GitHub では Release の公開日時も確認します。タグに対応する Release の照会が 404 を返したときに限り、Git の日時だけで判定します。その他の API エラー、下書きの Release、公開日時の欠落や不正があれば、そのサブモジュールをスキップします。
- GitHub 以外では、一時リポジトリに候補のタグを取得し、タグとコミットの ID がリモートの一覧と一致することを確認します。
- 注釈付きタグではタグの作成日時（tagger）とコミット日時（committer）の遅い方を使います。軽量タグには作成日時がないため、コミット日時を使います。どちらの日時からもタグの push 日時は分かりません。

`--submodule-tags` に `--max-change patch` を加えると同じマイナー系列、`--max-change minor` なら同じメジャー系列の中で新しい版を探します。`major` を含め `--max-change` を明示した場合、親が記録したコミットを指すリモートタグから現在の版を 1 つに特定できなければスキップします。明示しない場合はグローバル設定の `max_change` にかかわらず更新幅を制限しません。ブランチの追跡で `--max-change` を指定した場合は警告します。OSV 関連のオプションと `--include-pinned` はどちらのモードにも適用されず、明示すると警告します。

未初期化の場合、作業ツリーにローカル変更がある場合、親が記録している参照コミットにステージ済みまたは未ステージの変更がある場合はスキップします。fast-forward を確認できない更新もスキップします。ドライランではサブモジュールのオブジェクトデータベースを変更しません。更新先のコミットがローカルになければ、実際の更新時に取得して履歴のつながりを検証します。

更新時はサブモジュールを detached `HEAD` でチェックアウトし、コミットと作業ツリーを照合します。Git が成功を返しても、ファイルや入れ子のサブモジュールに差分が残れば失敗として報告します。入れ子の更新は自動実行しません。必要なら `.gitmodules` を確認し、対象のサブモジュール内で `git submodule update --init --recursive` を実行してください。

新しい参照コミットは親リポジトリの未ステージの差分になります。`git diff --submodule=log` で内容を確認してから、対象のパスをステージしてコミットしてください。未初期化の場合は、先に親リポジトリで `git submodule update --init -- <path>` を実行してください。

## エコシステム別の詳細

この章は参照用です。depup がどの宣言を読み、どう書き換えるかを正確に知りたいときに、使っているエコシステムの節を引いてください。すべてのエコシステムに共通する規則は「[バージョン指定と書き換え](usage.ja.md#バージョン指定と書き換え)」にあります。

`package.json`（Bun catalogs を含む）と `composer.json` は、セクション名やパッケージ名が JSON エスケープで書かれていても更新できます。書き換えるのは依存セクション直下の文字列値だけで、ネストしたオブジェクトや配列は変更しません。元のキー表記、空白、改行コードは保持します。

### Node.js

npm の各版の公開日は、レジストリの `time` から読み取ります。日時が欠けているか不正な場合も、age フィルターが無効ならその版を候補に残します。フィルターが有効で、公開日を確認できずに更新を見送った場合は `release date unavailable for <version>` と表示します。

npm の [x-range](https://github.com/npm/node-semver#ranges) は、演算子・空白・先頭の `v`・ワイルドカードの表記を保って更新します。たとえば `2.3.4` を選ぶと、`>=  v1.2.X` は `>=  v2.3.X` になります。上限が先にある `<3 >=1.x` は、`3.0.0` が公開済みでも `<3 >=2.x` までしか進めません。単独の `>1.x`、`<2.x`、`<=2.x` は解析しますが、値そのものを含む下限がないため書き換えません。

ワイルドカードとして扱うのは版の数値部分だけです。`>=1.0.0-next.1 <1.0.0-rc.x` の `next.1` と `rc.x` はどちらもプレリリース識別子です。`+build.x.1` のようなビルドメタデータの `x` も識別子の一部として扱います。

`package.json` で更新するのは `dependencies`、`devDependencies`、`peerDependencies`、`optionalDependencies` です。`overrides` などのセクションは変更しません。

プロジェクトの設定で公開の npm レジストリ以外から取ることにしている依存は、対象外にします（`non-public source`）。scope のレジストリ（`.npmrc` / `.yarnrc` の `@scope:registry`、`.yarnrc.yml` の `npmScopes`、`bunfig.toml` の `install.scopes`、`pnpm-workspace.yaml` の `registries`）はその scope のパッケージを、既定のレジストリの差し替え（`registry`、`npmRegistryServer`、`install.registry`）は公開のレジストリを明示した scope 以外のすべてのパッケージを外します。depup は registry.npmjs.org しか問い合わせないため、更新すると同名の公開パッケージの版を書き込むおそれがあります（dependency confusion）。ミラーは私設のレジストリと区別できないので、同じく外します。これらのファイルは、マニフェストのディレクトリからリポジトリのルート（リポジトリの外なら実行のルート）までを読み、ホームディレクトリの設定や環境変数は読みません。読めない設定や、URL に環境変数を使うなど解釈できない設定があれば、影響しうる依存を外します（`source could not be verified`）。npm alias は参照先のパッケージの scope で判定します。

npm レジストリのメタデータで、空でない `deprecated` メッセージが付いた版は更新候補から外します。プレリリースや `latest` タグが指す版も対象です。空のメッセージは非推奨指定の解除として扱います。文字列以外の値は npm と同じ JavaScript の真偽値で判定し、`null`・`false`・数値のゼロは非推奨とみなしません。候補が残らない場合は、その依存をスキップして現在のバージョンを維持します。 レジストリのフィルタですべての版が除外された場合、既存のスキップ理由 `fetch failed: no versions available` を表示します。このスキップは終了コードに影響しません。

チルダの従来形式 `~>` は単独でも比較子の組でも使えます。`~>1.2 <3` は版の桁数を、`~> 1.2.X <3` はワイルドカードを保ちます。`>=1.2.0 ~> 1.2.x` では先頭の下限だけを進めるため、後ろの指定に従って更新先を 1.2 系に絞ります。

npm の `=1.2` や `=1` のように、セグメントの一部だけを書いた比較（partial comparator）は固定指定ではありません。node-semver では `=1.2` が「1.2.x のどれでもよい」（`>=1.2.0 <1.3.0` と同じ）という意味になるためです。depup は `=` 演算子と、書かれているセグメント数を保って更新します（`=1.2` → `=2.3`、`=1` → `=2`）。

npm の comparator set（空白で区切った比較演算子の組）では、`1.2 <2.0.0` の `1.2` のように演算子を付けずに書いた部分バージョンも下限として扱い、その形を保ったまま更新します（`1.2 <2.0.0` → `1.9 <2.0.0`）。

node-semver の文法ではハイフンレンジの両端にワイルドカードも書けるため、`1.x - 2.x` のような形も解析・更新します。ただし depup が他の箇所で受け付けない端点（`1.x.3` のようにワイルドカードの後ろに数値が続く形式や、完全な浮動指定の `*`）は、ここでも受け付けません。

npm では、更新対象として解析する前に、バージョン文字列のプレリリース識別子とビルドメタデータ識別子を検証します。アンダースコアを含む識別子（`1.2.3-rc_1`）、空の識別子を含む形式（`1.2.3-alpha..1`）、先頭がゼロの数値プレリリース識別子（`1.2.3-01`）は対象外にします。書き換えると、`package.json` に不正な制約を書き出してしまうためです。

先頭ゼロの検証は、ビルドメタデータを切り落としてから行います。SemVer ではビルド識別子にハイフンや先頭ゼロを含められるため、`1.0.0+2024-01` や `1.2.3+00` のようなバージョンは有効なものとして更新対象に残します（検証するのはプレリリース部分だけです）。

Bun のワークスペースでは、ルートの `package.json` にあるトップレベルの `catalog` / `catalogs` と、`workspaces.catalog` / `workspaces.catalogs` を解析・更新します。ワークスペース内パッケージの `"react": "catalog:"` や `"jest": "catalog:testing"` のような参照は `catalog:` のまま残し、共有の catalog 定義側のバージョンだけを更新します。`pnpm-workspace.yaml` で定義する pnpm の catalogs は、まだマニフェストとして解析していません。pnpm の catalogs を参照する `package.json` の `catalog:` は、安全のため対象外にします。

### Python

PyPI の公開日には、取り下げられていないファイルのうち最も新しいアップロード日時を使います。後から wheel が追加されると、版全体の待機期間がその日から始まります。有効な日時がないファイルが一つでもあれば、その版は公開日不明として扱います。

ライブラリ利用者向けの下限を保ったまま開発用の依存だけを更新するには、`pyproject.toml` のセクション名を含むパスでグループを 1 つ指定します。

```toml
[project.optional-dependencies]
client = ["httpx>=0.27.0"]

[dependency-groups]
dev = ["httpx>=0.28.0"]
```

```bash
depup --python-group dependency-groups.dev --only httpx --max-change patch --dry-run
depup --python-group dependency-groups.dev --only httpx --max-change patch
```

どちらのコマンドも `dev` の宣言だけを調べます。条件を満たす最新のパッチ版が `0.28.1` なら、2 番目のコマンドは `dev` を `httpx>=0.28.1` に更新し、`client` は `httpx>=0.27.0` のまま残します。`client` だけを更新する場合は `project.optional-dependencies.client` を指定します。

`--python-group` は `--python` を兼ねます。次のパスから 1 つを指定してください。グループ名は大文字小文字やドットも含めてキーの綴りに合わせ、TOML の引用符は外します。各マニフェストでそのパスに直接書かれた宣言だけが対象です。該当するグループがないファイルは変更せず、`include-group` の参照先もたどりません。

| 宣言 | パス |
|---|---|
| プロジェクトの依存とオプション依存 | `project.dependencies`、`project.optional-dependencies.<name>` |
| 依存グループ | `dependency-groups.<name>` |
| Poetry | `tool.poetry.dependencies`、`tool.poetry.dev-dependencies`、`tool.poetry.group.<name>.dependencies` |
| PDM、Rye、uv | `tool.pdm.dev-dependencies.<name>`、`tool.rye.dev-dependencies`、`tool.uv.dev-dependencies` |

既定ではグループをまたいで宣言を比較します。`--python-group` を指定すると、そのグループ内だけで比較します。対象範囲内で同じ指定が複数あれば、更新を 1 件と数え、該当する宣言をすべて書き換えます。パッケージ名は大文字小文字を区別せず、連続する `-`・`_`・`.` を同一視します。元の名前の綴りは各宣言に残ります。制約の表記、extras、環境マーカー、Poetry の付帯属性が異なる場合は、引き続きその依存の書き込みを拒否します。取得元は常にファイル全体で確認します。Poetry の `path`・`git`・`url` 指定がある名前は、別のグループでも PyPI への問い合わせから外します。

PEP 621 / PEP 735 / Poetry に加えて、uv の旧形式 `[tool.uv] dev-dependencies` と PDM の `[tool.pdm.dev-dependencies]` も読み取ります。`[tool.uv.sources]` で PyPI 以外を指す依存（`workspace = true` / `git` / `path` / `url` / `pypi` 以外の `index`）は、ワークスペースのメンバーやカスタムインデックスの依存を PyPI の同名パッケージで上書きしないよう、対象外にします。Poetry の複数行の依存テーブル（`[tool.poetry.dependencies.<name>]` / `[tool.poetry.group.<g>.dependencies.<name>]`）と、TOML の引用符付きキー（`"zope.interface"` / `"ruamel.yaml"`。ドットを含む名前は、TOML では引用符で囲む必要があります）も解析・更新します。

`[project]` / `[tool.rye]` / `[tool.uv]` セクションで書き換えるのは `dependencies` / `dev-dependencies` 配列だけで、`name` / `description` / `keywords` などのメタデータ文字列は、PEP 508 の依存指定に見えても書き換えません。PEP 508 のバージョン指定は `>=3.5,<4,` のような末尾カンマを許しており、depup は下限を更新するときもこのカンマを残します。単一の制約の末尾カンマ（`requests>=2.28,`）も同じで、カンマを除いた制約として扱います（`==1.2.3,` は固定指定のままです）。Poetry で `pypi` 以外の `source` を指定した依存も、depup が PyPI しか問い合わせないため対象外です。PEP 621 の依存を `tool.poetry.dependencies` で補足している場合も同じです。Poetry の複数制約の配列形式（`foo = [{version = "<=1.9", python = ">=3.6,<3.8"}, {version = "^2.0", python = ">=3.8"}]`）も対象外です。depup は配列の要素ごとに `requires_python` を判定しないため、どの要素を書き換えればよいかを安全に決められません。

PyPI 以外をデフォルトのインデックスにしている `pyproject.toml` では、すべての依存を対象外にし、警告を 1 回表示します。該当するのは、Poetry の `priority = "primary"` / `"default"` の source、uv の `[[tool.uv.index]] default = true` や `[tool.uv] index-url`、PDM による `pypi` の上書きです。depup は PyPI しか問い合わせないため、更新すると非公開パッケージが同名の公開パッケージに置き換わります。

Python の互換リリース指定（compatible release、`~=`）は PEP 440 に従います。`~=1.2`（= `>=1.2,<2.0`）と `~=1.2.3`（= `>=1.2.3,<1.3.0`）は上限のある範囲として扱い、その範囲内で更新します。`~=1.2.3` は 1.2 系、`~=1.2` は 1.x 系の中に留まります。書き換えでは元のセグメント数を維持します（`~=1.2` → `~=1.9`。`~=1.9.0` にすると上限が `<1.10.0` に狭まるため）。下限にプレリリースや post リリースを付けた `~=5.0rc1`（= `>=5.0rc1, ==5.*`）は、リリースのセグメント数をそろえて `~=5.2` と書き換えます。単一セグメントの `~=1` は無効な形式なので対象外です。

PEP 440 の前方一致（prefix matching）は、`==1.2.*` / `!=1.2.*` のように、リリース番号の末尾に `.*` を付けて `==` か `!=` と組み合わせた指定でだけ受け付けます。`>=1.0.*`、`~=1.0.*`、`==1.0a1.*`、`==1.0.post1.*`、`==1.0+local.*` のような無効な形式は、解析の時点で対象外にします。`===1.0.*` は PEP 440 の arbitrary equality（バージョンとして解釈せず、文字列として完全に一致させる指定）なので、前方一致ではなく固定指定として扱います。

Poetry の `[tool.poetry.dependencies]` では、演算子のないバージョン文字列（`requests = "2.28.0"`）は `==2.28.0` と同じ完全一致の指定です（Poetry 公式ドキュメントの "Exact requirements"）。depup は文字列形式でも inline table（`{ version = "1.26.0", optional = true }`）でも、これを固定指定として `pinned` でスキップします。`--include-pinned` を付けたときは、演算子を付けないまま新しいバージョンへ書き換えます（`4.2.1` → `5.0.0`）。演算子なしを完全一致とみなすのは Poetry の設定内だけです。pip や PEP 508 の依存指定では演算子が必須なので、演算子のないバージョンは受け付けません。

PEP 440 の local version（`+` 以降のラベル）は、SemVer のビルドメタデータとは別物として、Python 固有の意味で扱います。固定指定と除外指定は、local ラベルを保ったまま解析しますが、書き換えません（`torch==2.1.0+cu121`、`!=1.0+local1`）。新しいバージョンがあれば、`parse error: constraint cannot be updated safely` としてスキップします。local ラベルは、同じ公開バージョン（public version）から作られた別ビルド（`cu121` は CUDA 12.1 向け）を指します。公開バージョンだけを進めると、存在しないビルドを指してしまいます。候補の比較では、local version を同じ公開バージョンより新しいものとして扱い（`1.0+local > 1.0`）、local 部分どうしも PEP 440 に従って比較します（`1.0+1 > 1.0+abc`、`1.0+abc.2 > 1.0+abc.1`）。PEP 440 が local ラベルを許していない順序比較・互換リリースの指定（`>=1.0+local`、`~=1.0+local`、`>=1.0+local,<2.0`）は対象外です。

PEP 440 のプレリリースは、区切り文字なしで書かれた場合（例: `2.0.0rc1`、`1.0rc1`、`1.0.0a1`）でも検出し、デフォルトで候補から外します。安定版を使っている依存が、rc 版へ誤って更新されることはありません。ポストリリース（`1.0.post1`）は対応する安定版より新しいものとして比較し、エポック（`1!2.3`）は比較で最優先します。プレリリースに付いたポストリリース（`1.0a1.post1`）も元のプレリリースより新しいものとして扱う（`1.0a1 < 1.0a1.post1 < 1.0`）ため、アルファ版を追っているユーザーもポストリリースの修正を取りこぼしません。

### Rust

`Cargo.toml` で書き換えるのは、`[dependencies]`、`[dev-dependencies]`、`[build-dependencies]`、`[workspace.dependencies]`、ターゲット固有の依存テーブルだけで、メタデータのテーブルは変更しません。

inline table は複数行に分けて書いてもかまいません（`features` の配列を改行した形や、TOML 1.1 で書ける改行を含む inline table）。その場合も `version` と git の `tag` を書き換えます。コメントや文字列の中にある `}` では表を閉じません。`version` という名前の依存を更新しても、別の依存の `version` フィールドはそのまま残します。

`alias = { package = "actual-crate", version = "1" }` のような Cargo のリネーム依存は、実際のパッケージ名でバージョンを取得し、マニフェスト上のキーへ書き戻します。`--only` / `--exclude` はどちらの名前でも指定できます。

演算子付きワイルドカードは、`= 1.*`、`^  1.x`、`~ 1.2.X` のように演算子の後ろに半角スペースを置けます。更新後も空白・演算子・ワイルドカードの位置を保持します。この Cargo の形式では、演算子の後ろのタブや全角空白は受け付けません。

テストでだけ `features` を足すために、同じ依存を `[dependencies]` と `[dev-dependencies]` の両方に書くことがよくあります。こうした宣言が同じ取得元（同じ表記の crates.io のバージョン指定、または同じ git の URL と参照）を指すなら、depup は 1 つの依存として扱います。問い合わせは 1 回、表示する更新は 1 件で、すべての宣言を書き換えます。バージョン指定は書かれた表記のまま比べるので、`"1.0"` と `"^1.0"` は別物として扱います。バージョン指定、git の URL や参照、`git` と併記した `version`、`package` で指すクレートのどれかが食い違う宣言はまとめず、その更新は曖昧として拒否します。

path 依存（`{ path = "../common" }`）は、公開用に `version` を併記していても対象外です。ローカルのクレートで解決されるためです。crates.io 以外のレジストリを指す依存（`crates-io` 以外の `registry = "..."`、または `registry-index = "..."`）も、depup が crates.io しか問い合わせないため対象外です。

crates.io の版の一覧と公開日は、cargo と同じ[公式の sparse index](https://doc.rust-lang.org/cargo/reference/registry-index.html) から取得します。sparse index は並列に取得できます。depup はマニフェストをまたいで最大 16 件の依存の版を同時に取得し、crates.io からは同時に最大 8 件を取得します。index を取得できない場合と、内容から一覧を確定できない場合（yank されていない版の公開日の欠落など）は、再試行も含めて 1 秒に 1 回までに抑えた crates.io API を使います。グローバル設定の `[age_exempt]` で公開者の例外を設定している場合は、版ごとの公開者を確認できる API だけで一覧を取得します。index の公開日は秒単位です。`[age_exempt.crates-io]` の `owners` を使う場合は、待機期間にかかる版があるときに所有者一覧を同じレート制限で照会します。

Cargo の Git 依存にも `--age` が効きます。ブランチやタグは `git ls-remote` で解決し、日時は GitHub API で確認します。

- GitHub のタグには、GitHub Release の公開日 (`published_at`) が必要です。公開日とコミット日時 (committer)、注釈付きタグならその作成日時 (tagger) のうち、最も新しい日時を使います。
- ブランチ、既定ブランチ、固定リビジョンでは、GitHub がコミットの署名を検証済み (`commit.verification.verified = true`) で、検証日時 (`verified_at`) が記録されている必要があります。検証日時とコミット日時のうち遅い方を使います。検証日時からは、そのコミットが初めてブランチに入った日時までは分かりません。
- Git に記録される日時は作成者が過去に設定できます。GitHub 以外の取得元や、GitHub で必要な日時を確認できない場合は公開日不明として更新を見送ります。例外は[配布元ごとの設定](configuration.ja.md#cargo-の-git-依存)で指定できます。

| 指定 | 動作 |
|------|------|
| `tag` | 待機期間を満たす安定版 SemVer タグへ更新する。新しすぎる場合は新しい順に最大 20 件を確認し、公開日不明のタグに当たったら更新を見送る。最新の安定タグが `--max-change` の上限を超える場合は `max-change=<LEVEL>` としてスキップし、上限内の古いタグは候補にしない |
| `branch`、または指定なし（デフォルトブランチ） | 待機期間を満たす先頭コミットが `Cargo.lock` の記録と異なるとき、または記録がないときに、更新として報告する。`Cargo.toml` は書き換えず、新しいコミットは `--install` で実行する `cargo update` がロックファイルに取り込む。`--install` を付けなければ何も書き込まない |
| `rev` | `--include-pinned` を付けてもハッシュは固定。指定コミットが新しすぎるときや日時を確認できないときは理由を表示する |

`tag` の書き換えは、バージョンの書き換えと同じ依存テーブルと `[patch.<registry>]` / `[patch.<registry>.<package>]` に限り、inline table でも複数行テーブルでも単一引用符・二重引用符を保ちます。Git 依存には OSV チェックを適用しません。`git ls-remote` に失敗した依存はスキップするだけで、終了コードは変えません。`git ls-remote` が端末で認証やホスト鍵の確認を求めることはありません。ssh の起動方法を `GIT_SSH`・`GIT_SSH_COMMAND`・`core.sshCommand` のどれでも決めていなければ `ssh -o BatchMode=yes` を使うので、確認が要るリモートはすぐに失敗します。

Cargo の `=1.2` や `=1` のように数値が 3 つ未満の `=` は、npm と同じく部分版の比較です。semver crate は `=1.2` を「1.2.x のどれでもよい」（`>=1.2.0, <1.3.0`）と読みます。depup は固定指定ではなく範囲として扱い、書かれているセグメント数を保って更新します（`=1.2` → `=1.4`）。`=1.2, <1.5` のように範囲の下限に書いた場合も同じです。`=1.2.3` は固定指定のままです。

Cargo の比較演算子による範囲指定では、`>=1.0, <2.0, >=1.0.100` のように 3 個以上の要件をカンマで区切った形式にも対応します。`^1.2.2, <1.5` のようにキャレット・チルダ・ワイルドカードと比較演算子を混ぜた複数要件も、`semver::VersionReq` で有効性を確かめたうえで範囲指定として検出します。上限がなく複数の下限が混在する制約（`>=1.2.3, ^1.3` など）は安全に書き換えられないため、スキップします。

#### 直接依存どうしの要求

Cargo は workspace ごとに、1 つの crate の版を semver 互換の系列（`0.3.x`、`1.x` など）ごとに 1 つだけ lock に置きます。そのため、同じ workspace の直接依存は互いの要求を満たす必要があります。depup は更新先を依存ごとに選ぶので、書き込む前に、Cargo の workspace ごとに選んだ更新先をまとめて確かめます。`--dry-run` でも確かめます。確かめる要求は次の 2 種類です。

- **公開版の要求。** `=x.y.z` で 1 つの版に固定した依存（`--include-pinned` を付けたときだけ更新します）は、その版をそのまま取り込みます。depup はその版の依存を crates.io の sparse index から読みます。更新候補を調べたときに同じ crate の情報を取得済みなら、その応答に含まれる依存を使います。たとえば `gpui-base 0.10.0` は `gpui-pre = "=0.3.12"` を要求します。`gpui-base` を `=0.8.0` から `=0.10.0` へ、`gpui-pre` を `=0.3.9` から最新の `=0.3.13` へ上げると、Cargo は workspace を解決できません。
- **同じ crate のほかの宣言。** 同じ crate を workspace の複数の場所で宣言していて、どれかの要求に上限がある（`=`、`~`、`<`、`<=`、ワイルドカード）場合は、それらの要求を同時に満たす必要があります。たとえば、あるメンバーの `solo = "1.0"` を `1.1` へ上げると、別のメンバーの `solo = "=1.0.0"` と衝突します。どちらも 1.x の系列だからです。

選んだ更新先が衝突する場合、depup は依存元（その公開版が要求を持ち込む crate）の新しい版を優先し、もう一方の更新先を、すべての要求を満たし、同じフィルター（age フィルター、OSV チェック、`--max-change` など）も通る最新の版へ下げます。上の例では、`gpui-base` を `=0.10.0` へ、`gpui-pre` を `=0.3.12` へ更新します。依存元の最新の版がほかと両立しない場合は、フィルターが許す依存元の古い版を新しい順に、宣言ごとに 16 個まで試します。どの組み合わせでも満たせない依存は、今の要求に据え置きます。

テキスト出力では、`--verbose` を付けなくてもどちらの場合も説明します。下げた更新の行の後には、次のような行が続きます。

```text
↳ Cargo requirements exclude 0.3.13 (gpui-base 0.10.0 requires gpui-pre =0.3.12)
```

今の版に据え置いた依存は、マニフェストの更新の後に示します。次の例では `gpui-base` を `--exclude` で除外したので、`gpui-base` は `=0.8.0` のままです。

```text
gpui-pre remains at 0.3.9: Cargo requirements exclude 0.3.13 (gpui-base 0.8.0 requires gpui-pre =0.3.9)
```

`--verbose` では、据え置いた依存を `held by Cargo requirements` の下にも並べます。JSON の出力では、同じ説明を `cargo_requirement` オブジェクトで示します（[更新されないとき](usage.ja.md#更新されないとき)を参照）。

確かめるのは、Cargo が確実に拒否する組み合わせだけです。

- 公開版の要求を持ち込むのは、`=x.y.z` で固定した宣言だけです。範囲の指定では、Cargo がどの版を選ぶかを depup は知ることができません。
- 公開版の依存のうち、通常の依存と build 依存を使い、ターゲット固有の依存も含めます。dev 依存、optional な依存（feature で有効にしたときだけ使う依存）、ほかのレジストリの依存は使いません。
- 実行前からマニフェストにあった衝突と、推移依存どうしの衝突は、Cargo の解決に任せます。
- `[patch]` や `[replace]` で差し替えた crate は確かめません。要求が crates.io ではなく差し替え先で決まるためです。
- `[workspace.dependencies]` の項目は、メンバーが `workspace = true` で継承しているときだけ数えます。
- yank された版が要求を満たせるのは、Cargo と同じく、`Cargo.lock` にすでにある場合だけです。
- Tauri プロジェクトでは、`tauri` crate を「[Tauri バージョン同期](#tauri-バージョン同期)」で揃えた major.minor の外へ下げたり、その外の版に据え置いたりしません。

workspace ごとのマニフェストは、マニフェストを読むだけの `cargo locate-project --workspace` を、ネットワークへの接続を止めて実行して求めます。このコマンドを実行するのは、要求が選んだ更新先に影響しうる場合だけです。

### Go

`go.mod` には `^` や `~` のような範囲指定がなく、完全なバージョンしか書けません。そのため Go では、バージョンの書き方だけでは意図的な固定と判断しません。`// pinned` コメントのない Go の依存は、`--include-pinned` の有無にかかわらず常に更新対象です。更新したくない依存には、行末に `// pinned` コメントを付けてください。付けた依存は `pinned` としてスキップし、`--include-pinned` を指定したときだけ更新します。`// indirect; pinned` のように、コメント内のどこに `pinned` があっても認識します。

Go の `exclude` ディレクティブに書かれたバージョンは、候補から外します（`exclude` の記述自体は書き換えません）。上流モジュールの最新の `go.mod` が `retract` したバージョン（単一のバージョンでも閉区間でも）も候補から外します。タグ付きのバージョンがないモジュールでは Go Proxy の `@latest` へフォールバックします。

age が有効なときだけ、更新候補の順に公開日を調べます。更新先がない場合は、「最新」と「公開直後」を区別するために必要なら、現在版の公開日も確認します。古いコミットに新しいタグを付けた版を早く選びすぎないよう、コミット日時（`.info` の `Time`）と Go Proxy が `.mod` に付けた `Last-Modified` のうち、遅い方を使います。どちらかが欠けているか読めない場合や、日時の照会が 404 の場合は、その版を候補から外します。それ以外の通信エラーは依存の取得失敗として報告します。age が無効でも、`retract` と `+incompatible` の判定に必要な `go.mod` は取得します。

Go の現在版が `+incompatible` で終わる場合は、新しい `+incompatible` 付きの版も候補に残し、`retract` で撤回された版を除きます。それ以外の現在版での判定基準は、SemVer の順で最初に現れる `+incompatible` の直前にある compatible なバージョンです。そのバージョンに本物の `go.mod`（Go Proxy が合成したものではないもの）があれば、それ以降の `+incompatible` をすべて候補から外します。この処理がないと、`github.com/libp2p/go-libp2p` が `v0.49.0` から 2018 年の `v6.0.23+incompatible` へ「更新」され、しかもビルドは通るため、誤りに気づけません。

`replace` ディレクティブで置き換えているモジュールは対象外です。`require` だけを更新すると `replace` が一致しなくなり、ローカルのパッチが気づかないうちに外れるためです。バージョンなしの `replace` はそのモジュールのすべての `require` を、バージョン付きの `replace` は同じバージョンの `require` だけを対象外にします。

`go.mod` では、`) // direct deps` のようにコメントが付いたブロックの終端も通常の終端として扱い、`require` / `replace` / `exclude` ブロックの解析と更新に反映します。`require "golang.org/x/text" "v0.14.0"` のように引用符で囲まれたモジュールパスやバージョンも解析し、引用符を保ったまま更新します。単一行・ブロック形式の `require` を更新するときは、元の改行コード（LF / CRLF）を維持します。

### Ruby

RubyGems では取り下げられていない汎用の `ruby` 版があるバージョンだけを候補にします。公開日には、取り下げられていない全プラットフォームのうち最も新しいアップロード日時を使います。有効な日時が一つでも欠けていれば、その版は公開日不明として扱います。

Gemfile で `~>` と明示的な上限を組み合わせた場合も、下限の桁数を保ちます。たとえば `2.3.4` を選ぶと、`gem 'example', '< 3', '~> 1.2'` は `gem 'example', '< 3', '~> 2.3'` になります。

Gemfile の依存宣言は、一般的な Ruby DSL 形式（`gem "rack", "~> 3.0"`）と括弧付きのメソッド呼び出し形式（`gem("rack", "~> 3.0")`）のどちらも解析・更新できます。更新時は元の呼び出し形式を保持します。同じ gem が複数箇所（例: トップレベルと `group :test` ブロックの両方）で宣言されている場合は、書き込み先が曖昧なので書き換えを拒否します。

`gem "pg", ">= 0.18", "< 2.0"` のような Gemfile の複合制約も解析・更新できます。進めるのは包含的な下限（`>= 0.18` のように値そのものを含む下限）だけで、元の引数の個数・順序・引用符の種類・空白・括弧付きの呼び出し形式・行末の `if` / `unless` 修飾子を保ったまま書き戻します。比較の基準は記述順に関係なく包含的な下限なので、`gem "pg", "< 2.0", ">= 0.18"` でも `0.18` を基準に判定します。書き換え後の制約を元の引数の個数へ分割できない場合（引数自体がカンマを含む場合など）は、安全でない書き換えはせずにエラーとして報告します。`gem "rack", "!= 2.2.4"` のような除外制約は、一部だけを更新すると意味が変わるため、スキップします。

Gemfile の次の宣言は対象外です。

- `gem "rake", Pins::RAKE` や `gem "rack", rack_version` のように、Ruby の定数や変数などの式でバージョンを指定した gem。
- バージョンを書かずに `git:` / `github:` / `bitbucket:` / `gist:` / `path:` / `source:` を指定した gem。RubyGems のレジストリ依存ではないためです。オプションキーは、hash-rocket 形式（`:git => '...'`）も同じように認識します。
- `git ... do` / `github ... do` / `path ... do` / `source ... do` ブロック内の gem。理由は同じです。
- 引数が次の行へ続く宣言（`gem "devise",`）。その行だけではバージョンを決められないためです。

`git:` などを指定していてもバージョンが明示されていれば、Bundler が gemspec のバージョンを検証するための制約として、source オプションを保ったまま解析・更新します。`platforms` / `install_if` のような通常のブロック内の gem は、ほかの gem と同じく処理します。行単位の `group:` / `groups:` オプションは、開発依存かどうかの判定に使います。

Bundler の `git_source(:name) { ... }` で登録したカスタムの git source ショートハンド（例: `gem 'rails', stash: 'forks/rails'`）も、組み込みの `git:` / `github:` と同じ規則で扱います。バージョンのない宣言は、レジストリ外の依存として対象外にします。

### PHP

`composer.json` で更新するのは `require` と `require-dev` です。`replace` / `provide` / `conflict` などのセクションは変更しません。明示的な等価演算子（`=1.2.3` / `==1.2.3`）は、演算子を保ったまま更新します。「等しくない」を `<>` で書いた除外制約（`<>1.2.3` など）は、解析しますが書き換えず、スキップします（[自動更新しない制約](usage.ja.md#自動更新しない制約)）。

依存の取得元を確認するときは、プロジェクトと各 `path` リポジトリの `composer.json` の先頭にある UTF-8 の BOM を読み飛ばします。

Composer の依存では、Packagist の `published-time` を基準に公開からの経過時間を判定します。古いコミットに最近タグを付けた版も、公開から待機期間を過ぎるまでは選びません。`published-time` が欠けているか不正な場合は、コミット日時（`time`）で補わず、公開日不明として age フィルタが有効な間は候補から外します。

Packagist 以外のリポジトリが供給しうる依存は、対象外にします（`non-public source`）。`repositories` で Packagist を無効にした場合（`"packagist.org": false`）はすべての依存を、`package` と `path` のリポジトリはそこで定義するパッケージ（`provide` と `replace` を含む）を、それ以外のリポジトリ（私設の `composer` リポジトリ、`vcs`、`artifact` など）は `only` に一致するもの、`exclude` に一致しないもの、どちらもなければすべての依存を外します。depup は Packagist しか問い合わせないため、更新すると同名の公開パッケージの版を書き込むおそれがあります。`canonical: false` でも同じです。解釈できないリポジトリの設定があれば、すべての依存を外します（`source could not be verified`）。Composer のグローバルの設定は読みません。

Composer のプラットフォームパッケージ（`php`、`hhvm`、`ext-*`、`lib-*`、Composer API パッケージなど）は対象外です。`1.0.0 as 1.1.0` のようなインラインエイリアスも対象外です。レジストリの最新版で上書きすると、エイリアスの宣言が壊れてしまうためです。

Composer と Packagist は、`composer/semver` の `VersionParser` に従って 1〜4 セグメントの数値バージョンを有効とみなします。depup も `1.2.3.4`、`^1.0.0.0`、`~3.4.5.6`、`1.0.0.*` のような 4 セグメントまでのバージョンを解析・更新できます。5 セグメント以上は無効なので対象外です。

Composer の修飾子（modifier）は区切り文字を省略でき、`.` / `_` も区切りに使えます（`composer/semver` の正規表現は `[._-]?`）。そのため depup は、`5.0.0alpha3` / `1.0.0.RC1` / `1.0.0_beta1` をプレリリース、`2.2.1p1` / `2.2.1pl1` / `2.2.1patch1` を元のバージョンより新しい修正版（patch alias）として扱います。どちらの形式も現在の Packagist に実在します（`nikic/php-parser` の `5.0.0beta1`、`laminas/laminas-diactoros` のセキュリティパッチ `2.2.1p2`）。

Composer は `~>` 演算子を受け付けない（`Invalid operator "~>"`）ため、PHP では `~>` を含む制約を対象外にし、Composer が読めない制約を書き戻さないようにしています。node-semver は `~>` を有効とするので、Node.js では受け付けます。

### Java（Gradle）

Gradle の依存では、Maven Central・Google Maven・Gradle Plugin Portal のアーティファクト単位の `maven-metadata.xml` から版一覧を取得します。最も近い `settings.gradle` / `settings.gradle.kts` の組み込みリポジトリ宣言を使い、ライブラリには `dependencyResolutionManagement`、プラグインには `pluginManagement` の順序を適用します。設定がなければ Maven Central、Google Maven、Plugin Portal の順に試します。設定された全リポジトリの版一覧を統合し、同じ版文字列の重複を除きます。各版を最初に掲載したリポジトリの POM の `Last-Modified` を使い、age フィルタを適用します。404 の取得先は飛ばしますが、その他の HTTP エラー・不正な XML・座標の不一致があれば、一部だけの一覧を使わず取得失敗を報告します。完全一致の現在版が版一覧に無い場合や、判定に必要な公開日が無い・不正な場合は取得失敗を報告します。たとえば待機期間が無効で、新しい版が `--max-change minor` の制限を超えるものしかない場合は、その版の POM を取得せず更新幅を理由に見送ります。

組み込みリポジトリは、Google Maven・Maven Central・Plugin Portal のいずれも、括弧付きの呼び出し（`google()`）とブロック形式（`google { content { ... } }`）に対応します。宣言順を保ち、同じリポジトリへの重複した宣言は1回だけ問い合わせます。`content` フィルタ自体は depup では解釈しません。

`strictly` / `require` / `prefer` / `reject` を使う Gradle の rich version 宣言は、`implementation("org.slf4j:slf4j-api") { version { ... } }` のような依存ブロック内でも解析します。文字列記法の短縮形でも、完全一致（`group:name:1.2.3!!`）、動的プレフィックス（`group:name:5.3.+!!`）、範囲（`group:name:[1.7, 1.8[!!`）、prefer 付きの strict 範囲（`group:name:[1.7, 1.8[!!1.7.25`）を解析できます。`strictly` または `require` で範囲を、`prefer` で優先するバージョンを指定している場合、depup は範囲を上限制約として維持したまま `prefer` の値を更新します。`reject` に列挙されたバージョンは候補から外し、`2.+` のような動的な reject や `[1.5,1.9)` のような範囲の reject も考慮します。

Gradle の宣言ラッパー `platform(...)` / `enforcedPlatform(...)` / `testFixtures(...)` にも対応しています。`implementation platform('com.google.cloud:libraries-bom:26.1.0')` や `testImplementation(platform("org.junit:junit-bom:5.10.0"))` のような BOM 宣言も解析・更新でき、開発依存かどうかはラッパーの外側にある configuration 名（`implementation` / `testImplementation` など）で判定します。

`ext.<name> = '...'` / `project.ext.<name> = "..."` のドット代入も `ext { ... }` ブロックと同じく変数として解決し、`${Versions.retrofit}` のような修飾付きの参照は最後のセグメントで解決します。同じ変数名が異なる値で複数定義されている場合は変数を解決せず、その変数を参照する依存は対象外になります。別オブジェクトの値を拾う誤更新を避けるためです。

`gradle/*.versions.toml` にある Gradle version catalog は、Java のマニフェストとして検出します。depup は `[libraries]` の `alias = "group:name:version"`、`module = "group:name"`、`group` / `name` / `version`、`version.ref` を解析し、参照先の `[versions]` もその場で更新します。`strictly` / `require` / `prefer` / `reject` / `rejectAll` を含む rich version table は、Gradle のビルドファイルと同じ規則で候補を選びます。`[versions.foo]` では対象のキーの値だけを更新し、コメント中の代入例はそのまま残します。`[plugins]` は plugin marker artifact（`<id>:<id>.gradle.plugin`）から版を取得し、インライン版または `version.ref` の形を保って更新します。

テーブルの見出しに空白を含む `[ libraries ]` や `[ libraries . junit ]` も認識します。更新時は見出しの空白や行末のコメントを保ちます。

別名は `junit`、`'junit'`、`"junit"` のいずれでも指定できます。たとえば `'junit' = 'junit:junit:4.13.2'` では、別名と値を囲む引用符を保ち、バージョンだけを書き換えます。

同じ Maven 座標と同じ `version.ref` を使う別名の宣言は、1 つの依存として扱います。ライブラリとプラグインの両方で同じプラグインマーカーを宣言した場合も同様です。共有する `[versions]` の項目は、参照するすべての依存を同じ版に更新できるときだけ 1 回書き換えます。同じ座標が異なる参照先を使う場合は、そのどれも書き換えず、別の依存からの更新も拒否します。

`gradle/wrapper/gradle-wrapper.properties` の配布 URL は、Gradle の公式版一覧を使って更新します。RC とマイルストーンは、ほかのプレリリースと同じく、Wrapper がすでにプレリリースを指しているときだけ選びます。そのため RC を指す Wrapper は、正式リリースが出ればそこへ更新します。スナップショット・ナイトリー・壊れた版は使いません。`-bin` / `-all` と改行形式を保持します。Wrapper を更新して `--install` を実行する場合、依存の処理より前に `./gradlew wrapper --gradle-version <version>` を 2 回実行し、スクリプトと JAR を揃えます（Windows では `gradlew.bat`）。`.depup` に `android` と記載した場合は、`android` に移動してそのディレクトリの Wrapper を実行します。独自の配布 URL は更新対象から外します。公式 URL を使う Wrapper に `distributionSha256Sum` が設定されている場合は、チェックサムを理由にスキップと表示します。`--include-pinned` を付けた場合も同じで、終了コードには影響しません。Wrapper として読むのは `gradle/wrapper/gradle-wrapper.properties` だけです。build スクリプトの `wrapper` タスクなどにある `distributionUrl` の設定は Wrapper として扱わず、そのスクリプトの依存も通常どおり検出します。Android Gradle Plugin を更新する場合は、[公式の対応表](https://developer.android.com/build/releases/about-agp)で選んだ Gradle Wrapper が必要最小版を満たすことを確認してください。

Gradle のビルドスクリプトでは、トップレベルの `plugins { ... }` にある `id("com.android.application") version "9.1.1"` や Groovy の `id 'org.springframework.boot' version '3.0.0'` を更新します。version catalog のプラグインと同じリポジトリで plugin marker を取得し、`apply false` の有無にかかわらず版の文字列だけを書き換えます。

Gradle の文字列記法では、`:resources@zip` や `@aar` のような classifier / extension の接尾辞を保持します。`//` の行コメントや `/* ... */` のブロックコメントの中だけにある依存宣言は無視します。Gradle version catalog では、バージョンが宣言されている TOML の文字列形式またはテーブル形式を保ったまま更新します。

`-SNAPSHOT` / `.SNAPSHOT` で終わるバージョンを直接指定した依存（`1.2.3-SNAPSHOT`、`1.2.3-SNAPSHOT!!`、`[1.2.3-SNAPSHOT]`）は対象外です。SNAPSHOT は、依存を解決するたびに最新のタイムスタンプ付きビルドを取り直す「動く参照」です。固定のリリース版へ書き換えると、ビルドに使われる中身が気づかないうちに変わります。`.Final` / `.RELEASE` / `-jre` / `-SP1` のような安定版の qualifier が付いたバージョンは、通常どおり更新します。

同じ Maven 座標で複数のビルドを配布している場合、depup は `-android`、`-jre`、`.jre8`、`-jdk5`、`-groovy-3.0`、`-0.6.x-compat` などが示す対象環境を維持します。現在版に接尾辞がない場合、同じ数値の版に接尾辞のない候補があればそちらを選びます。たとえば `0.9.1` と `0.9.1-0.6.x-compat` があれば `0.9.1` を選びます。

Gradle の `resolutionStrategy { force ... }` / `constraints { }` / `dependencySubstitution { }` の中に書かれた座標は対象外です。これらのブロックは、他の場所で宣言済みのバージョンを再掲するものです。別々の宣言として扱うと同じ座標が重複し、書き込み先が曖昧になって更新できなくなります。

JVM 系の milestone 版はプレリリースとして扱い、現在のバージョンが安定版なら候補から外します。対象は `4.0.0-M1`、旧 Spring Boot のドット区切り `2.0.0.M1`、省略しない綴りの `-milestone1` です。この扱いがないと、`assertj-core 3.24.2` が `4.0.0-M1` へ、`junit-bom 5.10.0` が `5.13.0-M3` へ、`spring-core 5.3.23` が `7.0.0-M6` へ更新されてしまいます。判定は「`m` の直後が数字」のトークンに限るため、JVM の安定版の qualifier（`.Final`、`-jre`、`-android`、`.RELEASE`、`.GA`、`-SP1`）や `-macos1` のような識別子を誤判定しません。他のプレリリースと同じく、現在のバージョンが milestone の場合は候補に milestone を残すため、次の milestone へ進めます。

### NuGet

従来の `packages.config` は更新を見送ります。アセンブリ参照も合わせて変えるため `nuget update` を使ってください。

`depup --nuget --dry-run --diff` で、現在のディレクトリと `.depup` に記載したディレクトリを調べます。`.csproj`、`.fsproj`、`.vbproj`、`.vcxproj` の `PackageReference` と、`Directory.Packages.props` の `PackageVersion` が対象です。`Version` 属性と子要素の両方を読めます。

```xml
<!-- プロジェクトごとに管理する場合 -->
<PackageReference Include="Newtonsoft.Json" Version="13.0.3" />
<!-- 集中管理する場合は Directory.Packages.props に記載 -->
<PackageVersion Include="Newtonsoft.Json" Version="13.0.3" />
```

集中管理する場合、プロジェクト側ではバージョンを省きます。depup は版が書かれている宣言だけを更新します。階層が分かれる場合はそれぞれのディレクトリを `.depup` に追加してください。MSBuild で単に版番号を指定すると下限を表します。`[1.2.3]` のような固定版には `--include-pinned` が必要です。範囲、ワイルドカード、プロパティ参照、重複、条件付きの宣言や上書き指定は維持します。`Version` や `VersionOverride` が曖昧な場合は該当するパッケージだけを見送り、ほかの依存の更新は続けます。同じファイルの `Include` と `Update` に同じ ID があれば、大文字と小文字の違いにかかわらずその ID は更新しません。`--install` でも MSBuild の実行や NuGet のロックファイルの復元は行いません。

公開元を検証できた nuget.org の掲載中の版が対象です。`CriticalBugs` や `Legacy` など、理由を問わず非推奨の版は候補から外します。すべての版が非推奨なら、その依存は更新しません。

対象からリポジトリのルートまでの `Directory.Build.props`、`Directory.Build.targets`、`Directory.Packages.props` とマニフェストの復元先を確認します。`NuGet.Config` がある場合は `<clear />` の後に nuget.org だけが残り、別の取得元への割り当てがない場合に限ります。任意のインポートや利用者設定は評価しません。

ネイティブファイルを同梱する場合、版を指定した要素に depup 独自の子要素 `DepupSha256` を追加できます。1行に64桁の16進数、空白、アーカイブ内のパスを記載します。大文字と小文字を区別し、必須のアーカイブ全体には `.` を指定します。更新時は選んだ版をダウンロードし、ディスクに展開せずに SHA-256 を計算して版と一緒に書き換えます。取得サイズと指定したファイルの展開後の合計はそれぞれ64 MiBまでです。取得に失敗した場合やファイルが見つからない場合、その依存の更新を中止します。配布前には発行元の署名も別途確認してください。

### Swift

Swift で対象になるのは、GitHub の URL で指定し、バージョンの要件を書いた依存だけです。GitHub 以外の URL と `branch:` / `revision:` の指定は対象外です。Swift Package Registry の `id:` 依存（`.package(id: "scope.name", ...)`）も、registry API のアダプターが未実装のため対象外です（将来対応する予定です）。

- URL は、HTTPS、scp 形式の SSH（`git@github.com:owner/repo.git`）、標準の SSH（`ssh://git@github.com/owner/repo.git`）、GitHub の SSH over 443（`ssh://git@ssh.github.com:443/owner/repo.git`）を解析します。
- GitHub のタグは `v1.2.3` と `V1.2.3` の両方を認識します。`Package.swift` の version requirement 文字列は、厳格な SemVer（`X.Y.Z`、先頭ゼロなし）として検証します。
- コメントや Swift の文字列に含まれる `.package(...)` は無視します。raw 文字列や複数行文字列も同様です。
- Swift パッケージごとに GitHub のタグを 1 ページ 100 件、最大 50 ページまで取得します。スナップショットのタグが数千件並んだ後にあるリリースも見つけられます。50 ページ目に続きがある場合は `GitHub tag list truncated` と報告し、その依存は更新しません。
- タグの一覧には日付がないので、age フィルターはタグの GitHub Release の `published_at` を取得します。公開済みの Release がないタグは、注釈付きでも公開日不明とします。同じ版を表すタグが複数ある場合 (`1.2`、`v1.2.0`、`1.2.0`) は、SwiftPM が選ぶタグ (`.` で区切った数が多いもの、同じなら `v` の無いもの) を使います。それでも順位が同じタグが残る場合 (`1.2.0` と `V1.2.0`) は、その版を日付なしとします。[age フィルター](usage.ja.md#age-フィルター)を参照してください。
- SwiftPM が Semantic Versioning 2.0.0 に従うのに合わせて、プレリリース識別子（`1.0.0-beta.1`）、ビルドメタデータ（`1.0.0+build.123`）、その両方を含む形式（`1.0.0-rc.1+sha.abc`）も解析・更新します。
- `.package(...)` の末尾に `traits: [...]`（SPM 6.1 の Package Traits）や `moduleAliases: [...]` のような引数があっても、version requirement だけを置き換え、ほかの引数は保ちます。
- `//` の行コメントや `/* ... */` のブロックコメントの中にある依存宣言は無視します。

### mise

mise（[jdx/mise](https://mise.jdx.dev)）の設定ファイルに書かれたツールバージョンも、他の言語と同じワークフロー（検出 → 解析 → 判定 → 書き込み）で更新します。バージョン一覧は `mise ls-remote <tool> --json` から取得するため、mise が対応するすべてのバックエンド（core / aqua / ubi / asdf / npm: / cargo: / go: / pipx: など）をそのまま扱えます。Windows では、`PATH` 上の `.cmd` / `.bat` シムでもバージョン一覧を取得できます。

depup は mise の確認を自動で承認せず、`MISE_YES` も設定しません。`mise ls-remote` が設定を信頼していないと報告した場合、depup はそのマニフェストを対象から外し、ツールの数にかかわらず標準エラー出力に警告を 1 回だけ表示します。設定の内容を確認し、信頼できる場合に限って `mise trust` を実行してください。プラグインの導入に確認が必要な場合など、ほかの取得エラーはツールごとに報告します。`--dry-run` でも同じ扱いです。

#### 対象ファイル

`mise.toml` / `.mise.toml` / `mise/config.toml` / `.mise/config.toml` / `.config/mise.toml` / `.config/mise/config.toml` / `.tool-versions`

`mise.local.toml`（個人のローカル上書き。通常は gitignore の対象）と `mise.<env>.toml`（環境別の上書き設定）は、特定の環境だけに効く設定です。更新すると、その環境の設定だけが利用者の気づかないうちに変わってしまうため、更新対象としては読み込みません。ただしローカル設定と、有効な `MISE_ENV` の環境設定にある明示 age は読み取り、制約を弱めないようにします。

#### バージョン指定の扱い

| 記法 | 例 | 扱い |
|------|-----|------|
| 完全一致 | `node = "26.7.0"` | 最新版へ更新 |
| 前方一致 | `node = "26"` / `"26.7"` | セグメント数を保って更新（`26` → `27`、`26.7` → `26.8`） |
| 明示セレクター | `go = "prefix:1.19"` | `prefix:` を保持して更新（`prefix:1.24`） |
| ベンダー付き | `java = "temurin-21.0.5"` | 同じベンダー内で更新（`temurin-21.0.9`） |
| `v` 付きのタグ | `shellcheck = "v0.10.0"` | バックエンドが返す版の `v` の有無にかかわらず、元の表記を保持（`v0.11.0`） |
| OTP 別ビルド | `elixir = "1.20.5-otp-28"` | 同じ OTP 向け（`-otp-28`）の版だけを候補にする。接尾辞がない場合は接尾辞なしの版だけを選ぶ |
| inline table | `python = { version = "3.13", virtualenv = ".venv" }` | `version` だけ更新し、他のオプションは保持。複数行に分けてもよい |
| テーブル形式 | `[tools.terraform]` + `version = "1.15.0"` | 同上 |
| 浮動指定 | `latest` / `lts` / `system` | 固定のバージョンがなく、更新するものがないため対象外 |
| 非バージョン | `ref:master` / `path:./shfmt` / `sub-2:lts` | 対象外 |
| 複数バージョン | `python = ["3.12", "3.13"]` | どれを更新すべきか決められないため対象外 |

`mise ls-remote java` が返す 3000 件超の候補の大半は、`temurin-` / `graalvm-community-` / `zulu-` などのベンダー接頭辞付きです。depup は現在の指定と同じ接頭辞の候補だけを残すため、`temurin-21` を使っているプロジェクトが `zulu-27` に書き換わることはありません。

プロジェクトの `pyproject.toml` に `[project].requires-python` がある場合、depup は mise の Python 更新候補をその PEP 440 制約で絞ります。`--mise` や `--install` を指定した場合も同じです。たとえば `>=3.14,<3.15` なら `3.14.10` から `3.14.11` へ更新でき、`3.15.2` は対象外です。条件を満たす新しい版がなければ現在の指定を維持します。`3.14` のような部分指定へ書き換える場合は、その指定が選ぶ最新版も制約を満たす必要があります。

`.depup` を使うモノレポでは、親の Python を継承する対象サブプロジェクトすべての `requires-python` を満たす版を選びます。子またはその途中のディレクトリの mise 設定（`.tool-versions` を含む）で Python を宣言すると、その配下の制約は親の Python に適用されません。

`[tools]` セクションだけを書き換え、`[settings]` / `[env]` / `[tasks]` / `[alias]` に同名のキーがあっても変更しません。引用符の種類（`"` / `'`）、行末コメント、改行コード（CRLF）、`.tool-versions` の空白の並びはすべて保持します。`node = { version = """26.7.0""" }` のような 1 行のインラインテーブルでも、版を囲む三重引用符を保持します。

タスクの複数行文字列に含まれるツール宣言は無視します。通常の文字列やコメントの中に三重引用符があっても、その後の `[tools]` 宣言は更新対象として読み取ります。

#### Node のパッケージマネージャーの版

mise 設定で npm・pnpm・Yarn・Bun の固定版を更新すると、プロジェクトの `package.json` の最上位にある同名の `packageManager` も更新します。mise の `bun` と `core:bun` はどちらも `bun@…` に対応します。

`.depup` に列挙したディレクトリなど、今回検出した子プロジェクトも対象です。同期の候補がある子では、書き込み前にそのディレクトリで `mise ls --current --json` を実行します。該当するパッケージマネージャーの設定元が親の設定ファイルだと確認できた場合だけ同期します。より近い設定や環境変数による上書きがあれば、そちらを優先します。コマンドが失敗した場合や出力が不正な JSON の場合は警告を表示し、その子の固定版を維持します。

`--mise` でも同期します。更新内容は `--dry-run --diff` や JSON の `package_manager_syncs` 配列で確認できます。`--install` で復元が必要になった場合は、mise 設定とそれに合わせて同期したすべての固定版をまとめて戻します。

pnpm 本体の更新では、固定版の書き換え前に Node の監査対象の依存グラフを読み取ります。監査対象に既存の pnpm ロックがあり、Node 依存の更新がない場合は、`pnpm --version` で新しい pnpm の版をロックに反映します。

`--install` では、更新した設定のディレクトリの下にあり、更新したパッケージマネージャーを使う Node のプロジェクトについて、`package.json` に `packageManager` がなくても Node の install より先に `mise install` を実行します。続いて、そのプロジェクトのディレクトリで適用される版を mise に確かめます (`mise ls --current --json`)。更新した宣言が適用されていれば、`mise which` が示す実行ファイルで install と、その後の lock の読み取り・監査・検証を行い、install のコマンドではそのディレクトリを `PATH` の先頭に置きます。Windows では、同じディレクトリにある同名の起動できるファイル (`npm.cmd` など) を使います。このため、`mise exec -- depup` や `PATH` 方式の `mise activate` で depup の起動時の `PATH` に古い版が残っていても、新しい固定版を古いパッケージマネージャーが扱うことはありません。宣言した版を mise が入れていない場合や実行ファイルを示せない場合は、Node の install を実行せずにその単位を戻します。より近い mise 設定や環境変数が別の版を選んでいるプロジェクトでは、`PATH` で見つかるパッケージマネージャーをそのまま使います。

mise の固定版がすでに最新版でも、`packageManager` だけが古ければ、mise 設定を変えずに同期します。たとえば `bun = "1.4.5"` と `"packageManager": "bun@1.4.3"` があれば、後者だけを `bun@1.4.5` に更新します。JSON では同期を `package_manager_syncs` に記録し、依存の更新件数には含めません。`--install` ではこの場合も `mise install` を実行します。

古い版にチェックサムが付いている場合や、同じツールが複数の mise 設定にある場合は、警告を表示して `packageManager` の指定を維持します。版が下がる場合や `--max-change` を超える場合も同様です。`--only` や `--exclude` で対象外になったツール、待ち期間が残るため更新を見送った版には同期しません。

#### lock の platform 情報

`[tasks.<名前>.tools]` で指定したツールも、その設定ファイルのロックに含まれます。別のツールを更新しても、タスク専用ツールの platform 情報を維持します。

`--install` では、`mise install` の実行前に既存の mise lock が持つ platform 情報を保存します。install で情報が欠けた場合は、対象のツールだけ `mise lock <tool...> --platform <元のplatform集合>` で再生成します。ツールごとの platform 集合と install の age 制約を引き継ぎ、形式のアップグレードや `--bump` による版の再選択は行いません。

再生成後は、platform のダウンロード情報が揃っていること、再生成中に解決済みの版が変わっていないこと、既存の `lockfile_version` が保たれていることを確認します。再生成に失敗した場合や結果が不完全な場合は、install 失敗として理由を表示し、[install の復元処理](usage.ja.md#パッケージマネージャーの実行--install)で対象のマニフェスト・lock・管理対象の sidecar を戻します。既存 lock の構造や更新先を安全に確認できない場合は、実行前の準備で停止します。platform 情報が揃っている場合や、保持すべき既存 lock がない場合は再生成しません。

#### mise と age フィルター

mise の `[settings] minimum_release_age` が**明示的に書かれている**場合は、pnpm・Bun の `minimumReleaseAge` と同じ[プロジェクトポリシー](usage.ja.md#適用される-age-の優先順位)として、CLI の `--age` と比べて長い方を採用します。採用するのは設定ファイルに書かれた値だけで、mise の組み込みのデフォルト（24 時間）は採用しません。書き方は「[`minimumReleaseAge` を読み取る設定ファイル](usage.ja.md#minimumreleaseage-を読み取る設定ファイル)」を参照してください。

> **注意**: mise の `m` は**分**（humantime 準拠）で、depup CLI の `--age 1m`（1 か月）とは単位が違います。`minimum_release_age = "1m"` は 1 分として扱われます。利用者が指定した期間を 1 分に短縮することはありません。1 か月にしたい場合は `"1M"` か `"30d"` と書いてください。

`mise ls-remote` は各マニフェストのスコープで実行し、解決済みの cutoff を `--minimum-release-age <日時>` で渡します。グローバル・ローカル・ツール単位の明示 age と環境変数も読み、depup の値より厳しい制約を維持します。ツール単位の値はスコープ全体の最も厳しい値にまとめます。`--no-age` は利用者のグローバル設定と `MISE_MINIMUM_RELEASE_AGE` を上書きします。プロジェクト・ローカル・ツール単位の設定、`MISE_CONFIG_FILE`、有効な環境別設定の明示制約は維持し、それらの制約がなく age が無効な場合に `0` を渡します。[オーナーまたはパッケージの設定](configuration.ja.md#配布元ごとにオーナーやパッケージを信頼する) で指定したツールは `0` でも追加照会し、許可された版だけを候補に加えます。`mise install` には通常の期限を渡します。age で絞られた候補はスコープごとに異なるため、depup の共有キャッシュには入れず、mise 自身のキャッシュを使います。`minimum_release_age_excludes` は depup では適用せず、設定されている場合は警告を表示します。

mise のバックエンドによっては、一部の版に `created_at` がありません。同じツール・同じベンダーのほかの版に日時があれば、日時不明の版は有効な age フィルターを通せず、公開日不明の理由でスキップします。そのツールの全版に日時がなければ更新は可能ですが、出力には日時不明と表示し、age は検証できません。欠けた日時を別の API へ問い合わせて補完することはしません。

公開日時を返さないバックエンドの age 制御は mise に委譲します。ただし、mise 自身も日時不明の版を許可します。トップレベルの完全固定・lock 済みの版も native の age 制限から外れます。推移的依存に cutoff を渡すのは `npm:`・`pypi:` の未固定依存だけです（[mise の仕様](https://mise.jdx.dev/configuration/settings.html#minimum_release_age)）。
