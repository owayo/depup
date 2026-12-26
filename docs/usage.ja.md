# 使い方ガイド

depup が依存ごとに更新先のバージョンをどう選び、どう書き戻すかを説明します。全体像は「[更新の基本ルール](#更新の基本ルール)」にまとめています。それ以降の章は、結果が思っていたものと違ったときに引く参照用です。オプションの一覧は[コマンドラインリファレンス](cli-reference.ja.md)に、エコシステムごとの規則は[エコシステムとモノレポ](ecosystems.ja.md)にあります。

## サプライチェーン攻撃への対策

公開から採用までの間に待機期間を設けると、メンテナーやレジストリが悪意のある版を見つけ、公開を取り下げる時間を取れます。デフォルトの待機期間は 1 週間です。更新候補は、OpenSSF のマルウェア報告も収録する OSV.dev に照会します。[OSV のデータソース](https://google.github.io/osv.dev/data/)

```bash
depup --dry-run --age 2w --osv --no-osv-risk-tradeoff
```

待機期間に 2 週間を指定して、マニフェストの更新をプレビューします。適用される条件は、プロジェクト設定と公開者の例外にも左右されます。`--osv` はグローバル設定で無効にしていても照会を有効にし、`--no-osv-risk-tradeoff` は既知の脆弱性がある候補を除外します。照会に失敗した場合は警告を表示し、未確認の版が候補に残る場合があります。[脆弱性チェック](#脆弱性チェックosvdev)

- **取得元の確認**。対応するプロジェクト設定を読み、私設レジストリを指す依存を更新対象から外します。同名の公開パッケージの版が誤って使われるリスクを減らします。[Node.js](ecosystems.ja.md#nodejs) ・ [PHP](ecosystems.ja.md#php)
- **解決された版の監査**。`--install` では、`Cargo.lock` と対応する npm・pnpm の lockfile で直接依存と推移依存を確かめます。lockfile の監査はパッケージマネージャー実行後なので、その時点でインストールスクリプトが実行済みのことがあります。対応する uv では、インストール前に報告済みのマルウェアを照会できます。[lockfile の監査](#推移的依存と-age-フィルター) ・ [uv のマルウェアチェック](#uv-のマルウェアチェックpreview)
- **Cargo の更新範囲**。通常の `--install` は、選んだ依存とその解決に必要な依存を更新します。全体を解き直すときは `--install --refresh-lock` を使います。[パッケージマネージャーごとのコマンド](#パッケージマネージャーごとのコマンド)

## 更新の基本ルール

depup は、固定されていない依存について公開済みのバージョンを調べ、以下の条件を満たす最新のものを選んでマニフェストを書き換えます。デフォルトの条件は次のとおりです。

- `package.json` の `"1.2.3"` のようにバージョンを 1 つに決めた指定は、意図的な固定（固定指定）とみなし、`--include-pinned` を付けない限り更新しません。Go と mise は例外です（[固定指定と `--include-pinned`](#固定指定と---include-pinned)）。
- 公開から 1 週間以上経過したバージョンだけを候補にします（[age フィルター](#age-フィルター)）。
- 既知の脆弱性がない版を優先します。既存の脆弱性を修正する更新は、脆弱性が残る場合も条件付きで許可します（[脆弱性チェック](#脆弱性チェックosvdev)）。
- 現在のバージョンが安定版なら、プレリリースは提案しません（[候補のバージョン順序とプレリリース](#候補のバージョン順序とプレリリース)）。
- 範囲指定は形と上限を保ち、下限だけを進めます（[範囲の上限と下限](#範囲の上限と下限)）。
- パッケージのメジャー更新は既定で許可します。制限するには [`--max-change`](#更新幅の制限--max-change) を使います。[GitHub Actions](ecosystems.ja.md#github-actions) では `depup --github-actions --max-change major` を実行したときだけメジャーを更新します。

このガイドでは、depup が更新しなかった依存を次の 2 つの用語で書き分けます。

- **スキップ**: 依存として認識したが、更新しなかったもの。出力の件数に含まれ、`--verbose` を付けると依存ごとに理由（`pinned`、`latest` など）を表示します（[更新されないとき](#更新されないとき)）。
- **対象外**: 更新できる依存として扱わず、出力にも現れないもの。レジストリ以外を指す宣言（Cargo の `path` 依存など。Cargo の git 依存は例外で、`git ls-remote` で確認します）、プラットフォームパッケージ（Composer の `php` など）、書き方が浮動指定や未対応のバージョン（`"*"`、`latest` など）がこれにあたります。

age フィルターや脆弱性チェックは、バージョンを候補から外すだけで、依存そのものは外しません。残った候補の中で最新のものへ更新し、現在のバージョンより新しい候補が 1 つも残らなかったときだけスキップとして報告します。

## 更新候補の絞り込み

設定で変えられる 3 つのフィルターが、選べるバージョンを絞り込みます。デフォルトで有効な age フィルターと脆弱性チェック、それに指定したときだけ効く `--max-change` です。どれも、実行ごとにオプションで指定することも、[グローバル設定ファイル](configuration.ja.md#グローバル設定ファイル)でデフォルトを変えることもできます。プレリリースや、範囲の上限を超えるバージョンも候補から外れます（[バージョン指定と書き換え](#バージョン指定と書き換え)）。

### age フィルター

`--age` オプションを指定すると、公開から一定期間が経過したバージョンにのみ更新します。公開直後の不安定なリリースを避けるための機能です。明示的に上書きしない限り、**デフォルトで 1 週間（`1w`）の age フィルターが適用されます**。

```bash
# デフォルト（--age 1w を指定したのと同じ）
depup

# 公開から 2 週間以上経過したバージョンにのみ更新
depup --age 2w

# 公開から 10 日以上経過したバージョンにのみ更新
depup --age 10d

# 公開から 1 か月以上経過したバージョンにのみ更新
depup --age 1m

# この実行に限り age フィルターを無効化
depup --no-age
```

age フィルターを適用するのは、depup がマニフェストに書き込むバージョンです。`--install` で解決される推移的依存の扱いは、[推移的依存と age フィルター](#推移的依存と-age-フィルター)を参照してください。[Cargo の Git 依存](ecosystems.ja.md#rust)では、固定ハッシュを含めてコミット日時を確認します。

Swift パッケージの版は GitHub Tags API から取得しますが、タグの一覧には日付がありません。age フィルターが有効なとき、depup は選ぶ順 (新しい順) に候補の公開日を取得し、期間を満たす版に当たった時点で止めます。タグの公開日は、そのタグの GitHub Release の `published_at` です。Release の無いタグは、注釈付きタグの作成日時 (`tagger.date`) をタグを作った時期の近似として使います。軽量タグには日付がありません。指すコミットの日時は、タグを打った日より古いことがあるためです。SwiftPM の順位が同じタグ (`1.2.0` と `V1.2.0` など) で表される版も、SwiftPM がどちらのタグを使うか分からないので日付なしとします。取得は 1 依存につき 5 回までで、この実行で既に分かった公開日は数えません (未認証の GitHub API は 1 時間に 60 回までです。`GITHUB_TOKEN` か `GH_TOKEN` を設定すると上限が上がります)。期間を満たす版が見つかる前に上限に達したら、古い版へは更新せず、まだ確かめていない最も新しい版を `release date lookup limit reached; <version> and older not checked` と示してスキップします。`--max-change` の範囲内に期間を満たす版が無いときは、範囲外の版も現在版に近い順に確かめます。期間を満たす版があれば、ほかのエコシステムと同じく `max-change=<LEVEL>` と報告するためです。レート制限の応答など取得の失敗は、公開日不明ではなく `fetch failed` と報告します。age が無効なときと、`[age_exempt]` で例外にした owner では、公開日を取得しません。

取得できない公開日を「古い日付」として扱いません。age フィルターが有効なとき、通常は公開日を返すレジストリで日時が欠けた版は候補から外します。これにより更新できない場合は `release date unavailable for <version>` と表示します。age が無効なら日時不明の版も候補になります。公開日を確かめられない Swift のタグも同じ扱いです。一部の mise ツールのように、全版で日時を返さないバックエンドは age が有効でも候補に残します。更新行には `release date unknown` と表示され、その版の age は検証できません。

#### 適用される age の優先順位

プロジェクトに書かれた最小公開期間（pnpm・Bun の `minimumReleaseAge`、mise の `minimum_release_age`）は**プロジェクトポリシー**として扱い、CLI の `--age` やグローバル設定ファイルの値より優先します。マニフェストごとに適用される age は、次の順で決まります（上ほど優先）。

1. プロジェクトポリシー（pnpm・Bun・mise の設定。読み取るファイルと、複数ある場合の扱いは下記）
2. CLI の `--age <DURATION>` または `--no-age`（両者は同時に指定できません。`--no-age` が効くのは、プロジェクトポリシーがない場合だけです）
3. `~/.config/depup/config.toml` の `age`（[グローバル設定ファイル](configuration.ja.md#グローバル設定ファイル)を参照）
4. 組み込みデフォルトの `1w`

プロジェクトポリシーが CLI の指定を上書きした場合、depup は実際に使われた設定ファイルを黄色の警告で表示します。

```text
⚠ --age ignored: project's minimumReleaseAge (14 days from pnpm-workspace.yaml) takes precedence
```

プロジェクトポリシーは `--age` でも `--no-age` でも上書きできません。別の値を使いたい場合は、プロジェクトのファイル側で値を変更または削除してください。

本来 `latest` と報告するケースで、確認できた現在版の公開日が適用される age の境界より新しい場合は、`newer than --age` と表示します。デフォルト、グローバル設定、プロジェクトの最小公開期間にも同じ判定を適用します。公開者の確認済み免除に該当する場合は、この理由を表示しません。マニフェストはそのまま維持し、現在版を古い版へ差し戻すことはありません。

該当する `max-change` や `release date unavailable` の理由は維持します。すべての候補が age で除外され、現在版より新しい若いリリースもある場合は、従来どおり `no suitable version` になります。若い現在版だけなら `newer than --age` です。Java の現在版の公開日は、verbose 出力で完全一致指定を処理するときに必要に応じて取得するため、日付を確認できた場合だけこの理由を表示します。

#### `minimumReleaseAge` を読み取る設定ファイル

**pnpm**（`.npmrc` → `pnpm-workspace.yaml` → `package.json` の順に探し、最初に見つかった値を使用）
- `.npmrc`（`minimum-release-age=10d`）
- `pnpm-workspace.yaml`（`minimumReleaseAge: 14400`、分単位）
- `package.json`（`pnpm.minimumReleaseAge` または `pnpm.settings.minimumReleaseAge`）

`.npmrc` は npm・pnpm と同じ ini の規則で読みます。引用符で囲んでいない値の `;` / `#` から後ろはコメント、同じキーは後の行が勝ち、`[section]` の見出しの後ろのキーはトップレベルの設定ではありません。読めない・解釈できない値は、それを受け継ぐマニフェストを言語に関係なく、更新先を選ぶ前に止めます（終了コード 2）。順位の低いファイルの値や、より弱い age へは切り替えません。

**Bun**（`bunfig.toml`）

```toml
[install]
minimumReleaseAge = 259200  # 秒単位。Bun 1.4.4 以降は "3d" でも指定可能
```

**mise**（`mise.toml` などの `[settings]`。`m` が分を表す点に注意。[mise と age フィルター](ecosystems.ja.md#mise-と-age-フィルター)を参照）

```toml
[settings]
minimum_release_age = "7d"  # s / m（分）/ h / d / w / M / y
```

pnpm・Bun・mise のうち複数に値がある場合は、より厳しい（大きい）値を採用します。pnpm の中では、各ディレクトリで最初に見つかった値を使います。pnpm のロックファイルがなくても設定を読み取ります。

各マニフェストの配置ディレクトリから実行ルートまでの明示設定を継承し、最も厳しい値を使います。兄弟プロジェクトの設定は候補選択に混ぜません。Cargo・pnpm・uv のワークスペース内で起動した場合は、ワークスペースルートのポリシーも読みます。Tauri の同期はアプリごとに行い、フロントエンドと Rust 側の設定をそれぞれ守ります。

Python と mise では、PM 自身の厳しい設定も維持します。uv は `uv.toml`、`[tool.uv]`、ユーザー設定、`UV_EXCLUDE_NEWER` の `exclude-newer`、`UV_CONFIG_FILE` で指定したファイルとシステム設定、mise はグローバル・ローカル・ツール単位の `minimum_release_age` 、`MISE_CONFIG_FILE` で指定したファイル、有効な `MISE_ENV` の上書き設定と `MISE_MINIMUM_RELEASE_AGE` が対象です。PM が実行ルートより上のディレクトリから継承するプロジェクト設定も維持します。mise では `--no-age` が利用者のグローバル設定と `MISE_MINIMUM_RELEASE_AGE` を上書きします。プロジェクト・ローカル・ツール単位の設定、`MISE_CONFIG_FILE`、有効な環境別設定の明示制約は引き続き適用します。uv の native 制約は `--no-age` の指定時も維持します。mise のツール単位の値と uv のパッケージ・index 単位の厳しい cutoff は、そのスコープ全体で最も厳しい値にまとめます。こうした明示制約があるスコープでは公開者の例外を無効にします。日付、日時、単一単位の期間、固定長の ISO 8601 期間に対応し、読み込み・解釈できない設定があれば、そのマニフェストの更新を止めます。

#### パッケージマネージャーごとの追加の制約

更新先を選ぶ際は、`--dry-run` でも次の言語別設定を読み、depup の待機期間と比べて長い方を使います。明示された制約は `--no-age` でも守り、その範囲では age の例外を無効にします。設定を読み取れない場合や値を解釈できない場合は、そのマニフェストの更新を止めます。

| 言語 | 設定 |
|---|---|
| Rust | Cargo の `registry.global-min-publish-age`（例 `"30 days"`）を読みます。depup の更新対象である crates.io に `registries.crates-io.min-publish-age` があればそちらを優先します。キーごとに、環境変数（`CARGO_REGISTRY_GLOBAL_MIN_PUBLISH_AGE` または `CARGO_REGISTRIES_CRATES_IO_MIN_PUBLISH_AGE`）、近いディレクトリの `.cargo/config.toml` または `.cargo/config`、Cargo ホームの順に探します。 |
| Node.js | npm の `.npmrc` の `min-release-age=30` は**日単位**です。同じファイルに `before` で ISO 形式の日付や日時を指定すると、そちらを優先します。Yarn の `.yarnrc.yml` の `npmMinimalAgeGate` は分単位の数値か `14d` などの単位付きで指定します。マニフェストのディレクトリとその祖先を調べ、Yarn のスコープ別設定も含めて最も長い期間を使います。 |
| Python | pip の `PIP_UPLOADED_PRIOR_TO` と `pip.conf`（Windows では `pip.ini`）の `[global]`・`[install]` の `uploaded-prior-to` を読みます。30 日間なら `P30D` と書きます。ISO 形式の日時も使えます（時差を省略すると現地時刻）。祖先ディレクトリ、システム、ユーザー、使用中の仮想環境、`PIP_CONFIG_FILE` の設定を uv の制約と合わせて判定します。 |

基準時刻は実行開始時に固定し、候補選択・Tauri 同期・Cargo 監査で共有します。インストール時には uv と mise に公開日時の上限を渡します。待機期間は pnpm には分単位、Bun には秒単位で切り上げて渡します。

### 脆弱性チェック（OSV.dev）

depup は更新候補を [OSV.dev](https://osv.dev/) で照会します。**チェックはデフォルトで有効**です。既存の脆弱性を修正できる場合は、新しい Medium／Low が加わる更新も、下の条件で許可します。この許可は既存の設定に新しいキーがなくても有効です。age や他の更新条件を満たす候補のうち、「既知の脆弱性がない版」「新しい脆弱性を増やさず、一部を修正する版」「下の許可条件を満たす版」の順に優先し、それぞれの中で最新の版を選びます。

脆弱性が残る更新を許可するには、重大度が判明した脆弱性を1件以上修正する必要があります。新たに加わる脆弱性1件ごとに、同じかそれ以上の重大度の脆弱性を別々に1件ずつ修正することが条件です。

- 新規 Medium の件数は、解消する Medium・High・Critical の合計件数まで。
- 新規 Medium と Low の合計件数は、解消する重大度が判明した問題の合計件数まで。
- 新規 High・Critical・重大度不明は許容しません。マルウェア（ID または別名が `MAL-` で始まる問題）が残る候補も、この例外では許可しません。

たとえば Critical または Medium を1件解消すれば、新規 Medium または Low を1件許可します。Low の解消で許可するのは新規 Low だけです。Critical 1件の解消で新規 Low 2件を許可することはありません。同じ重大度の入れ替えも認めるルールなので、実際のリスクが必ず下がるという意味ではありません。

件数はパッケージごとに数えます。前後の版を通じて別名の ID を推移的にまとめ、撤回された問題は無視し、残存する問題を解消と数えません。RustSec の informational な勧告（`unmaintained`・`unsound`・`notice` など）も脆弱性として数えません。保守の終了などの告知は修正版がなく全版に付くことが多く、数えるとどの版へも更新できなくなるためです。同じ問題を GHSA など別のデータベースが脆弱性として登録していれば、その記録で判定します。重大度は OSV のラベルと CVSS v3 ベクトルから、判明した中で最も高いものを使います。対応しない評価方式しかなく、有効なラベルもない場合は不明とします。比較基準は Rust／Node では確認できた Cargo／対応する npm・pnpm の lockfile、Python／Ruby／PHP では固定指定の版です。Go と Java は宣言より新しい版へ解決され得るため、宣言だけでは例外を適用しません。lock がない、曖昧、非公開、検証できない場合は、範囲指定の下限で代用せず例外を適用しません。

これらの条件で許可した更新は、脆弱性が残ることを警告します。修正した脆弱性・新たに加わる脆弱性・更新前から残る脆弱性の内訳も表示します。`✓ OSV` マークは付けません。JSON の更新には、比較した版と問題の内訳を持つ `osv_risk_tradeoff` を追加します。既知の脆弱性がある候補をすべて除外するには、`--no-osv-risk-tradeoff` またはグローバル設定の `osv_risk_tradeoff = false` を使います。OSV チェック自体は維持します。

`--install` と `--install --refresh-lock` の最終 lock 検証では、新しく入った脆弱版と実行前からある脆弱版を区別します。問題のある版がすべて実行前から lock にあり、新しく加わった版に既知の脆弱性がなければ、更新を保持し、影響する版と脆弱性 ID を警告して終了コード 2 にします。`--no-osv-risk-tradeoff` でもこの扱いは同じで、候補選択では引き続き脆弱な候補を拒否します。既存の問題と同じ ID でも、影響する版が新しく入った場合は残存として許可しません。比較元がない・未確認・OSV 照会に失敗した場合はこの例外を認めず、マルウェアも引き続き拒否します。変更のないパッケージは、この差分検査の対象外です。pnpm と Cargo では、宣言が修正版を許す場合に `--install --refresh-lock` で再解決すると、残った脆弱版を取り除けることがあります。

```bash
# OSV チェックはデフォルトで実行される
depup

# 明示的に有効化（グローバル設定の `osv = false` を上書き）
depup --osv

# OSV を有効にしたまま、既知の脆弱性がある候補をすべて除外
depup --no-osv-risk-tradeoff

# この実行に限り OSV チェックを無効化（グローバル設定とデフォルトを上書き）
depup --no-osv
```

- OSV.dev の API は公開されており、認証トークンは不要です。
- Composer のパッケージ名は小文字にして Packagist の名前で照会します。Gradle Wrapper は Maven の `org.gradle:gradle-core` で照会します。マニフェストと結果の表示では元の依存名を保ちます。
- Gradle のプラグインマーカー（`<id>:<id>.gradle.plugin`）からは、プラグイン本体の Maven 座標を特定できません。マーカーは OSV に照会せず、`✓ OSV` も付けません。
- OSV への要求は同時に最大 16 件です。空きを待つ照会は 1 回の一括の要求（`/v1/querybatch`、1 回に最大 100 件）にまとめて送り、記録がある版だけ記録の中身を取得します。OSV が記録を複数のページに分けて返した場合は、すべてのページを読みます。途中のページを読めなければ、読めたページだけで判定せず、照会の失敗として扱います。
- Swift パッケージは照会しません。OSV は Swift のパッケージをリポジトリの完全な URL で識別しますが、depup は GitHub の `owner/repo` で識別するため、照会しても一致しません。
- mise のツールも照会しません。バックエンドごとにバージョン体系も名前空間も異なり、OSV の 1 つのエコシステムに対応付けられないためです。
- Cargo の git 依存も照会しません。
- OSV への送信失敗、HTTP 429、5xx は最大 3 回再試行します。最初の候補を照会できない場合は、従来どおり `✓ OSV` を付けずにその版を残します。候補を除外した後で照会に失敗した場合は、検査済みで保留中のリスク低減候補があればそれを採用し、なければ更新を見送ります。失敗は `Warnings:` 欄（JSON では `errors` 配列）に表示され、終了コードは変わりません。

OSV で更新可能な版をすべて除外した場合、スキップ理由は `no eligible update without known vulnerabilities` になります。通常のテキスト出力にも、除外した版と、マニフェストの比較基準となる版の脆弱性 ID を表示します。比較基準の版は lockfile に入った版を表すものではありません。公開済みの版と対応付けられない場合や、OSV への問い合わせに失敗した場合は、未確認であることを示します。

この場合、`--age` だけで除外された新しい版も、新しい順に最大 5 件調べます。既知の脆弱性がない版が見つかれば、その版と、適用される age を満たす UTC の日時を表示します。範囲の上限、プレリリースの除外、reject、`--max-change` は引き続き守り、待機期間が終わる前には採用しません。問い合わせの失敗や上限による未確認も表示します。JSON には `--verbose` がなくても該当のスキップを出し、理由を `known_vulnerabilities` とします。`osv` オブジェクトに除外した版 (`skipped_versions`)、比較基準の版 (`current_version`)、脆弱性の有無と ID (`current_vulnerable` / `current_advisories`)、問い合わせのエラーを記録します。age 待ちの安全な版が見つかれば、`safe_after_age` に `version` と `eligible_at` も記録します。

通常の `--install` と `--install --refresh-lock` では、age 検証の後に Cargo と対応する npm／pnpm の lock を再検査します。変更した公開レジストリのパッケージは、実行前後それぞれに共存する全バージョンをまとめて比較します。同じ修正を複数の追加版で使い回せず、別の版に残る問題は解消と数えません。最終結果を許可または確認できない場合は、影響する install 単位を実行前に戻し、終了コード2にします。変更のないパッケージの安全性を保証する検査ではありません。

Cargo.lock の age 差し戻しでは、install の復元処理が終わった後も最終 lockfile に残る差し戻し先を OSV で調べます。脆弱性があれば ID を、確認できなければ未確認であることを通知します。通知によって差し戻し先や終了コードは変わりません。`--no-osv` は、これらの追加照会も無効にします。

**優先順位（高い順）**
1. CLI の `--osv` または `--no-osv`（両者は同時に指定できません）
2. `~/.config/depup/config.toml` の `osv`
3. 組み込みデフォルト（`true`。チェックを実行）

毎回の実行でチェックを無効にするには、[グローバル設定ファイル](configuration.ja.md#グローバル設定ファイル)で `osv = false` にします。

#### フォールバック例

候補がこのルールを満たさなければ、1つ古い候補を調べます。既知の脆弱性がない更新には `✓ OSV` マークが付きます。

```text
$ depup --install --include-pinned
./package.json (Node.js) — 9 updates, 41 skips
  @mui/icons-material   9.0.1 → 9.1.0 [minor] (2026/06/08 08:30) ✓ OSV
  @mui/material         9.0.1 → 9.1.0 [minor] (2026/06/08 08:29) ✓ OSV
  @tanstack/react-query 5.100.14 → 5.101.0 [minor] (2026/06/02 19:24) ✓ OSV
  next                  16.2.6 → 16.2.9 [patch] (2026/06/09 23:02) ✓ OSV
  openai                6.39.1 → 6.42.0 [minor] (2026/06/03 22:39) ✓ OSV
  react                 19.2.6 → 19.2.7 [patch] (2026/06/01 18:00) ✓ OSV
  react-dom             19.2.6 → 19.2.7 [patch] (2026/06/01 18:01) ✓ OSV
  @types/node           25.9.1 → 25.9.2 [patch] (2026/06/05 22:33) ✓ OSV 🔧
  @types/react          19.2.15 → 19.2.17 [patch] (2026/06/05 20:10) ✓ OSV 🔧

Notices:
  OSV excluded 1 vulnerable candidate(s); these notices did not stop the run. Details: --verbose.

Summary:
  9 package(s) updated (4 minor, 5 patch)
  41 package(s) skipped
```

この例では、dompurify の 3.4.8 を候補から外したあと、条件を満たす候補が残りませんでした。そのため dompurify は更新されず、41 件のスキップに含まれています。安全なバージョンが見つかった場合は、更新行の下に除外した候補の件数が付きます。`--verbose` では `↳ OSV skipped: <バージョン> (<勧告 ID>)` と詳細を表示します。

候補の除外は、脆弱なバージョンを設計どおりに避けたことを知らせる通知で、終了コードには影響しません。通常表示では途中で脆弱性IDを繰り返さず、`Notices:` に件数をまとめます。`--verbose` では版と脆弱性IDも表示します。OSV の照会失敗は `Warnings:` に示し、JSON の `errors` には元の診断を残すため、CI でも詳細を確認できます。

### 更新幅の制限（`--max-change`）

`--max-change <LEVEL>` を指定すると、バージョンをどこまで上げてよいかを制限できます。

```bash
# patch のみ許可（1.0.0 → 1.0.5 OK、1.0.0 → 1.1.0 NG）
depup --max-change patch

# patch と minor を許可（1.0.0 → 1.5.3 OK、1.0.0 → 2.0.0 NG）
depup --max-change minor

# デフォルト（major を含むすべての更新を許可）
depup --max-change major
```

新しい候補がすべて上限を超える場合は、`max-change=<LEVEL>` という理由でスキップします。上限内に新しい候補があれば、その中の最新へ更新します。上限内の最新では書き換えが要らない指定（`4.x`、RubyGems の `~> 7.1`、mise の `node = "22"` など）でも、上限を超える新しい版があれば `max-change=<LEVEL>` と報告します。タグを追う Cargo の git 依存は扱いが異なり、最新の安定タグが上限を超えていれば、日時の確認に進まず `max-change=<LEVEL>` としてスキップします。

**優先順位（高い順）**
1. CLI の `--max-change <LEVEL>`
2. プロジェクトの `.depup.toml` の `[mise.max_change]` に指定した mise ツールの値
3. `~/.config/depup/config.toml` の `max_change`
4. 組み込みデフォルト（制限なし）

## バージョン指定と書き換え

この章の規則は、すべてのエコシステムに共通します。扱うのは、どの指定を固定とみなすか、範囲をどう進めるか、どの形式を保つか、どの制約を書き換えないか、候補をどの順で比べるか、書き込みで何を保つかです。1 つのエコシステムだけに関わる規則は「[エコシステム別の詳細](ecosystems.ja.md#エコシステム別の詳細)」にまとめています。

### 固定指定と `--include-pinned`

バージョンを 1 つに決めた指定（完全一致）は意図的な固定とみなし、デフォルトでは `pinned` としてスキップします。このガイドでは、これを固定指定と呼びます。

| 言語 | 指定例 | デフォルトで更新 |
|------|--------|------------------|
| Node.js | `"1.2.3"` | ❌ |
| Node.js | `"^1.2.3"`、`"~1.2.3"`、`"=1.2"` | ✅ |
| Python | `"==1.2.3"`、Poetry の `"1.2.3"` | ❌ |
| Python | `">=1.2.3"`、`"^1.2.3"` | ✅ |
| Rust | `"=1.2.3"` | ❌ |
| Rust | `"1.2.3"`、`"^1.2.3"` | ✅ |
| Go | `// pinned` コメント付きの `v1.2.3` | ❌ |
| Go | `v1.2.3` | ✅ |
| Ruby | `'1.2.3'`、`'= 1.2.3'` | ❌ |
| Ruby | `'~> 1.2.3'`、`'>= 1.2.3'` | ✅ |
| PHP | `"1.2.3"` | ❌ |
| PHP | `"^1.2.3"`、`"~1.2.3"` | ✅ |
| Java | Gradle の完全一致（`'g:a:1.2.3'`） | ❌ |
| Java | Gradle の strict 記法（`1.2.3!!`） | ❌ |
| Java | Maven の Hard requirement（`[1.0]`） | ❌ |
| Java | Gradle の動的バージョンや範囲（`5.3.+`、`[1.7, 1.8[!!`） | ✅ |
| NuGet | `Version="1.2.3"` | ✅ |
| NuGet | `Version="[1.2.3]"`, `packages.config` | ❌ |
| Swift | `exact: "1.2.3"` | ❌ |
| Swift | `from: "1.2.3"`、`.upToNextMinor` | ✅ |
| mise | `node = "26.7.0"` | ✅ |

`--include-pinned` を付けると、固定指定も更新対象になります。付けない場合は固定指定の依存をレジストリに問い合わせないため、新しいバージョンがあるかどうかも出力からは分かりません。

> **注意**: Go と mise は例外で、完全一致のバージョンを固定指定とみなさず、`--include-pinned` なしで更新します。Go の依存を据え置くには、その行に `// pinned` コメントを付けます（[Go](ecosystems.ja.md#go)）。mise のツールを据え置くには `--exclude <ツール名>` を指定します。名前はすべての言語で照合されるため、たとえば `--exclude node` は npm の `node` パッケージも除外します。

### 範囲の上限と下限

depup は上限付きの範囲制約を守ります。排他的な上限（`<` など）と包含的な上限（`<=` など）のどちらにも対応します。

```text
">=3.5.0,<4.0.0"   → ">=3.9.1,<4.0.0"
">=1.0,<=2.0"      → ">=2.0,<=2.0"
"4.0.0..<5.0.0"    → "4.99.0..<5.0.0"
"4.0.0...4.9.9"    → "4.9.9...4.9.9"
"1.2.0 - 2.0.0"    → "1.9.3 - 2.0.0" （npm のハイフンレンジ）
"1.0 - 2.0"        → "2.0.9 - 2.0" （npm / Composer の部分バージョンの上限は `<2.1` に展開）
"[1.0,2.0)"        → "[1.9.3,2.0)" （Maven 形式）
"[1.0,2.0]"        → "[2.0,2.0]" （Maven 形式）
"[1.0,2.0.Final)"  → "[1.9.3,2.0.Final)" （Maven の qualifier）
"[1.0,2.0-beta1-SNAPSHOT)" → "[1.9.3,2.0-beta1-SNAPSHOT)" （ハイフンで区切った複数部分からなる Maven の qualifier）
"[1.0,2.0["        → "[1.9.3,2.0[" （Maven の排他的な上限の別表記 `[`）
"<4.0.0"           → スキップ（上限のみの制約）
">1.0.0"           → スキップ（排他的な下限）
"]1.0,2.0["        → スキップ（Maven の排他的な下限）
```

依存に上限付きの範囲（例: `>=3.5.0,<4.0.0`、`>=1.0,<=2.0`、`4.0.0...4.9.9`）がある場合、depup は次のように動作します。

- 上限を超えるバージョンは提案しません。
- 包含的な上限（`<=`、`...`）では、上限値そのものも候補に含めます。
- マニフェストファイル内の元の制約の形を維持します。
- 範囲内の最新バージョンに合わせて、下限側だけを更新します。

npm / Composer のハイフンレンジで、`1.0 - 2.0` のように右辺が部分バージョンのときは、右辺の `2.0` を `2.0.x` とみなし、排他的な上限 `<2.1` として解釈します。そのため `2.0.x` は候補に残り、`2.1.0` 以降は候補から外れます。

比較子を並べた範囲（`>=1.2.5 ^1.2.0`、`>=1.2.5, ~1.2, <2.0`）では、`^`・`~`・`~>`・x-range（`1.2.x`）・部分バージョンが持つ暗黙の上限も上限として扱います。`^1.2.0` は `<2.0.0` です。`~1.2` は npm と Cargo では `<1.3.0`、Composer では `<2.0` で、RubyGems の `~> 1.2` も `<2.0` です。Cargo の裸の `1.3` は `^1.3` と同じなので `<2.0.0` です。書き換えで新しいバージョンに置き換わる先頭の下限（`^1.2.5 <3.0.0` の `^1.2.5`）の上限は使いません。

上限には、Python の `rc`・`post`・`dev` や Composer の `RC`・パッチ修飾子（`p`・`pl`・`patch`）も含めます。たとえば `>=1.0rc1,<1.0rc3` は `>=1.0rc2,<1.0rc3` へ更新できますが、`1.0rc4` は選びません。Composer の `>=1.0.0 <=1.0.0p2` は `>=1.0.0p2 <=1.0.0p2` へ更新できます。上限が複数ある場合も、候補選択と同じ言語別の順序で最も厳しいものを選び、同値なら排他的な上限を優先します。Ruby の英字セグメントは通常のバージョンとして扱い、`<=1.0.x` を npm のワイルドカードに相当する `<1.1` へ広げません。

上限の導出は10進文字列の加算で行います。数字の桁数が大きくても、Python の prefix matching や compatible release の上限は失われません。`==18446744073709551616.1.*` に対して `18446744073709551617.0.1` は候補にならず、epoch も保持します。各形式の仕様は [Python のバージョン指定](https://packaging.python.org/en/latest/specifications/version-specifiers/)と [Composer のバージョン制約](https://getcomposer.org/doc/articles/versions.md)を参照してください。

### 元の指定形式の維持

depup は元のバージョン範囲の形式を維持します。チルダ（`~`）のように、書かれたセグメント（`.` で区切った数字）の個数で許容幅が決まる指定では、その個数も保ちます。最後のグループは固定指定なので、`--include-pinned` を付けたときだけ更新します。

```text
# 演算子とチルダの幅（npm / Cargo / Composer / RubyGems）
"^1.2.3" → "^2.0.0"  （キャレット維持）
"~1.2.3" → "~1.3.0"  （チルダ維持）
"~1.2"   → "~1.9"    （チルダのセグメント数を維持。`~1.9.3` のように増やすと許容幅が狭まる）
"~1"     → "~2"      （1 セグメントのチルダはメジャー単位の幅を維持）
"~1.2 <2.0.0" → "~1.9 <2.0.0" （空白区切りで比較演算子と組み合わせたチルダもセグメント数を維持）
"~1, <5.0" → "~4, <5.0" （Cargo の複数要件でもチルダの幅を維持）
"~> 7.0" → "~> 8.1"  （RubyGems の悲観的演算子、セグメント数を維持）
">=1.0.0" → ">=2.0.0" （範囲維持）

# Python（pyproject.toml）
"requests (>=2.28,<3); python_version < '3.12'" → "requests (>=2.31,<3); python_version < '3.12'" （PEP 508 の括弧とマーカーを維持）
"coverage [toml] >=7,<8" → "coverage [toml] >=7.6,<8" （PEP 508 extras の空白を維持）
"'paramiko>=3.5.0,<4.0.0,'" → "'paramiko>=3.9.1,<4.0.0,'" （PEP 508 の末尾カンマを維持）
"'paramiko>=3.5.0,<4.0.0'" → "'paramiko>=3.9.1,<4.0.0'" （TOML リテラル文字列の引用符を維持）

# ワイルドカード・x-range・部分バージョン
"1.x" → "2.x" （ワイルドカード形式を維持）
"1.2.x - 2.3.x" → "1.9.x - 2.3.x" （npm のハイフンレンジ、端点がワイルドカード）
"1.x.x" → "2.x.x" （複数のワイルドカード位置を維持）
"1.2.*" → "1.3.*" （ワイルドカード形式を維持）
"v1.*" → "v2.*" （先頭の `v` を維持）
"V1.*" → "V2.*" （Composer の大文字 `V` を維持）
"^1.x" → "^2.x" （npm のキャレット + ワイルドカード、演算子を維持）
"~1.2.x" → "~2.3.x" （npm のチルダ + ワイルドカード、演算子を維持）
"=1.x" → "=2.x" （npm の等号 + ワイルドカード、演算子を維持）
"=1.2" → "=2.3" （npm の partial comparator、演算子を維持）

# Gradle / Maven
"5.3.+" → "5.4.+" （Gradle のプレフィックスを維持）
"5.3.+!!" → "6.1.+!!" （Gradle strict の動的プレフィックスを維持）
"[1.7, 1.8[!!" → "[1.7.36, 1.8[!!" （prefer なしの Gradle strict 範囲）
prefer("1.7.25") → prefer("1.7.36") （Gradle rich version の strict 範囲内の prefer）
"org.slf4j:slf4j-api:[1.7, 1.8[!!1.7.25" → "org.slf4j:slf4j-api:[1.7, 1.8[!!1.7.36" （Gradle strict 範囲の prefer 短縮記法）

# Gradle / Maven の固定指定（--include-pinned を付けたときだけ更新）
"1.2.3!!" → "2.0.0!!" （Gradle strict を維持）
"[1.0]" → "[2.0]" （Maven の Hard requirement を維持）
"[1.2.3.Final]" → "[1.3.0]" （Maven の Hard requirement、qualifier 付き）
group = "com.google.guava", name = "guava", version = "32.1.2-jre" → version = "33.4.0-jre" （Gradle Kotlin の map 記法）
junit = "junit:junit:4.13.2" → "junit:junit:4.13.3" （Gradle version catalog の library）
guava = "32.1.2-jre" → "33.4.0-jre" （Gradle version catalog の version 参照）
"group:name:1.0.0:classifier@zip" → "group:name:1.1.0:classifier@zip" （Gradle の classifier / extension を維持）
```

### 自動更新しない制約

安全に書き換えられない制約は、部分的に更新せずにスキップします。新しいバージョンがある場合の理由は `parse error: constraint cannot be updated safely` で、ない場合は `latest` です。主な例は次のとおりです。

- npm / Composer の OR 制約（`^1 || ^2`）と、Composer の後方互換表記である単一パイプ（`^1 | ^2`）
- `!=` を含む除外制約（`!=1.2.3`、`>=1.0, !=1.5.0, <2.0`）と、Composer で「等しくない」を `<>` と書いた除外制約（`>=1.0 <>1.5.0 <2.0`、`>=1.0,<>1.5.0,<2.0`）
- 上限のみの制約（`<4.0.0`、`<=2.0`）
- 排他的な下限の制約（`>1.0.0`）
- 下限のない Maven 形式の範囲（`(,2.0]`）と、下限が排他的な Maven 形式の範囲（`]1.0,2.0[`）

npm には `!=` という比較演算子がないため、npm の制約に `!=` が含まれていれば対象外にします。

次の指定はスキップではなく対象外にし、出力にも出しません。

- 完全な浮動指定（常に最新版を指す指定）。`"*"`、npm の dist-tag（`"latest"` など）、Gradle の `"latest.release"` / `"latest.integration"` / `"latest.milestone"` / ユーザー定義の `latest.<status>` が該当します。書き換えると、完全一致のバージョンに変わってしまうためです。
- 数字を含まない複数セグメントのワイルドカード（Composer の `*.*` / `v*` / `V*` / `x.x`）と、下限も上限も空の Maven 形式の範囲（Java / Gradle の `[,]` / `(,)`）。受け付けると、何も変わらない更新を毎回報告したり、「常に古い」と誤判定したりするためです。
- `1.x.3` や `^x.0.0` のように、ワイルドカード文字（`x` / `X` / `*`）の後ろに数値セグメントが続く形式。node-semver や Rust の semver クレートでは無効な x-range で、受け付けると不正な制約を書き出すため、解析の時点で対象外にします。

### 候補のバージョン順序とプレリリース

更新候補のバージョンは、エコシステムごとの規則で大小を比べます。

| エコシステム | 比較の規則 |
|--------------|------------|
| Node.js / Rust / Go / Swift | SemVer。`1.0.0-1` のように `-` の後ろが数字だけの場合もプレリリースとみなし、`1.0.0` より小さいものとして扱う。ビルドメタデータは大小の比較で無視するため、`1.1.3` と `1.1.3+spec-1.1.0` の違いだけでは更新しない |
| Python | PEP 440 の正規化と順序 |
| Ruby | RubyGems のセグメント順。英字またはハイフンを含むバージョンはプレリリース |
| PHP | composer/semver の規則。patch alias（`-p1` / `-pl1` / `-patch1`）は、対応する安定版より新しいものとして扱う |
| NuGet | 最大4個の数値を比較し、プレリリースのラベルでは大文字と小文字を区別しない |
| Java / mise | Gradle 公式のバージョン順序 |

数値セグメントは桁数の上限なしで比べるため、巨大な数値でも桁あふれしません。

現在のバージョンが安定版の間は、プレリリース（alpha・beta・rc・canary・dev など）を候補から外します。現在のバージョンがすでにプレリリースなら、次のプレリリースや安定版へ進めるよう、プレリリースも候補に残します。安定版の依存にプレリリースを提案させるオプションはありません。非推奨を示す接尾辞の付いたバージョンも同じ扱いで、`serde_yaml 0.9.33` を `0.9.34-deprecated` へは更新しません。

### 書き込みの共通原則

ファイルは、書き込みごとに異なる一時ファイルを使ってアトミックに置き換えます。Windows で異なるマニフェストを同時に書く場合も、一時ファイルを共有しません。一時ファイルの作成に失敗しても、その場所にあった既存ファイルは残し、後始末ではその書き込みで作成した一時ファイルだけを削除します。

depup が書き換えるのは、解析した依存宣言だけです。依存宣言以外の場所は、パッケージ名やバージョンが書かれていても変更しません。たとえば `package.json` の `overrides`、`composer.json` の `replace` / `provide` / `conflict`、`Cargo.toml` や `pyproject.toml` のメタデータのテーブルがこれにあたります（対象のセクションは[エコシステム別の詳細](ecosystems.ja.md#エコシステム別の詳細)を参照）。値を書き換えるときは、周囲の書き方も保ちます。TOML マニフェストでは、基本文字列（`"..."`）とリテラル文字列（`'...'`）のどちらも、引用符の種類を変えません。

書き込み先が曖昧なとき、depup は書き込みを拒否し、エラーとして報告します（終了コードは 2）。同じ依存キーがマニフェスト内で複数回宣言されている場合と、複数の Gradle 依存が 1 つのバージョン変数や version catalog の `version.ref` を共有している場合がこれにあたります。固定指定の宣言のように変えてはいけない宣言を、巻き添えで書き換えないためです。複数の宣言がそれぞれ更新になっても、エラーは依存ごとに 1 行だけ出します。`Cargo.toml` では、同じ取得元を指し、バージョンを同じ表記で書いた宣言は 1 つの依存として扱い、まとめて書き換えるので拒否しません（[Rust](ecosystems.ja.md#rust) を参照）。ブランチを追う Cargo の git 依存のように、マニフェストを書き換えない更新は拒否しません。

Python では、グループ間で指定と付帯属性が一致する宣言を既定でまとめて更新します。重複の確認と書き換えを 1 グループに絞るには、`depup --python-group dependency-groups.dev --only httpx` のように [`--python-group`](ecosystems.ja.md#python) を指定します。

## ロックファイルの再解決（`--install --refresh-lock`）

`depup --install --refresh-lock` は、マニフェストの制約内で pnpm と Cargo のロックファイルを再解決します。直接依存の更新が 0 件でも、間接依存を更新できます。共有 workspace の lock は 1 回だけ処理します。通常の `--install` の動作は変わりません。

pnpm は、pnpm 10 と 12 が対応する引数で、先に `update --no-save --lockfile-only --ignore-scripts` を実行します。宣言済みの制約を保持し、再解決中は script を実行しません。workspace では全メンバーとルートを含めます。検査を通ったあと、`pnpm install --frozen-lockfile` で実体化します。この段階の script 実行はプロジェクトの通常の許可設定に従い、両コマンドに同じ age 設定を渡します。オプションに対応しない pnpm は明示的に失敗し、制限を外して再実行しません。ほかの Node パッケージマネージャーは再解決の対象外です。lock がまだない場合は、`pnpm-workspace.yaml` または `packageManager` フィールドで pnpm と判定できる必要があります。

Cargo は `cargo update` のあと、既存の age 差し戻しと最終検証を行います。どちらの言語でも、age 検証後の lock に新しく入った公開レジストリ版を OSV で調べます。OSV の通信・解析失敗や age 検証の失敗があれば、その共有 install 単位を復元します。

Cargo の age 検証では、最終 lock に残った違反・未確認の版のうち、この実行で新しく入った版と、監査を完了できなかった問題を復元の理由にします。実行前からあった若い版や、差し戻しで実行前の若い版に戻ったものは警告と終了コード 2 で報告し、ほかの更新を保持します。この場合も再解決は `completed` と表示し、差し戻しの結果 lock が実行前と同じなら `changed` は `false` です。

外部 git・私設レジストリ・リモート tarball の取得元や版の変更、Tauri の直接依存の npm/Cargo 版の不整合も復元の対象です。独立したプロジェクトは続行します。ローカルの workspace/path 依存は公開レジストリの監査対象にしません。変更がない既存版の安全性を証明する検査ではありません。`--no-age` と `--no-osv` の設定の優先順位は従来どおりです。

初めて `Cargo.lock` を作るときは、Git 依存の `rev` に書いた 40 桁の完全なコミットハッシュが、Cargo が lock に記録したコミットと一致し、適用される age の条件も満たす場合に採用します。ブランチ・タグ・短縮ハッシュ・名前付きの ref を使う依存が入った場合は、作成した lock を従来どおり削除します。crates.io の版には設定どおり age と OSV の検査を行います。

変更されたパッケージで、実行前の脆弱版と新しく加わった安全な版が共存する場合は、更新を保持し、再解決を `completed` と表示して終了コード 2 にします。拒否理由には実際に問題のある版だけを挙げ、実行前からある版と新しく入った版を分けて示します。問題のない版を脆弱版として表示しません。

`--only`、`--exclude`、`--max-change` とは併用できません。グローバル設定の `max-change` も対象で、ファイルを変更する前にエラーにします。言語フィルターは維持し、dry-run ではパッケージマネージャーを起動しません。通常出力の `Lock refresh` と JSON の `lock_refreshes` 配列で実行結果を示し、間接依存の変更を直接依存の更新件数へ足しません。PM の失敗は終了コード 1、検証の失敗は 2 です。両方あれば 1 を優先します。復元では後述のとおり、インストール成果物と外部の編集を保持します。

## パッケージマネージャーの実行（`--install`）

`--install` を指定すると、depup はマニフェストを書き換えたあと、プロジェクトごとにパッケージマネージャーを実行します。ロックファイルやインストール済みのパッケージを、新しいバージョンに合わせるためです。

- install を実行するのは、1 件以上更新したマニフェストだけです。`--dry-run` のときは実行しません。マニフェストへ書き込めなかった更新は数えません。
- Node は pnpm workspace の共有ルート、またはマニフェストのあるディレクトリで install を実行します。`--only` または `--exclude` があると、Rust は共有 Cargo.lock のディレクトリ（lock の新規生成時は workspace ルート）へまとめます。`--only` があると、PHP は更新した composer.json のディレクトリで実行します。それ以外は [`.depup`](configuration.ja.md#depup-設定ファイル) がなければ対象ディレクトリ（PATH 引数）を使い、あれば更新したマニフェストを含む対象のうち最も深いディレクトリを使います。
- install は 1 つずつ、ディレクトリのパス順に実行します。同じディレクトリでは、言語ごとに 1 回だけです。パッケージマネージャーの出力は画面に流さずに depup が受け取り、標準エラー出力は install が失敗したときだけ表示します。

既存のテキスト形式のマニフェストと lock は、Windows でも元の LF または CRLF をファイルごとに保持します。マニフェストの先頭の UTF-8 の BOM（Windows PowerShell 5.1 の `Set-Content -Encoding UTF8` などが付けます）は、読むときに外し、書き戻すときに付け直します。パッケージマネージャーの実行後と、追跡対象の Cargo age 調整後に元の改行形式へ戻します。解決したバージョンや、書き込み後の末尾改行の有無は変えません。新規ファイルはパッケージマネージャーの改行形式を使います。元から改行が混在するファイル、改行のないファイル、バイナリ、mise の sidecar メタデータは改行を変換しません。

mise では、`mise install` が成功しても既存の platform 情報が欠けていれば、対象のツールの lock を再生成します。元の platform 集合と lock の形式を保てない場合は、install 失敗と同じ復元処理を行います。詳しくは「[lock の platform 情報](ecosystems.ja.md#lock-の-platform-情報)」を参照してください。

mise 設定の更新で Node のプロジェクトが使う npm・pnpm・Yarn・Bun の版が変わる場合は、先に `mise install` を実行します。そのプロジェクトの Node の install には、mise が入れた版を使います。詳しくは「[Node のパッケージマネージャーの版](ecosystems.ja.md#node-のパッケージマネージャーの版)」を参照してください。

install が失敗すると、そのプロジェクトのマニフェストと既知のパッケージマネージャー管理ファイルを復元します。最後に `Error: Some package manager installs failed` を出し、終了コード 1 で終わります。起動不能、ポリシーや実行範囲の準備エラー、保存用コピーの取得失敗、Gradle Wrapper の更新失敗も対象です。Cargo.lock、pnpm workspace、Tauri プロジェクト、Gradle Wrapper を共有する処理は、まとめて成功か復元にします。失敗した単位の残りの処理は実行しません。独立したプロジェクトの処理は続け、成功した変更を残します。

mise や uv の共有範囲を有効な設定から安全に確認できない場合は、パッケージマネージャーの実行前に準備失敗として書き込みを復元します。workspace のルートから起動した場合も同様です。workspace の `**` などの複雑なパターン、mise の独自設定パスや入れ子の monorepo、`.mise/config.toml` など別の設定位置にある monorepo 設定が該当します。

mise プロジェクトが入れ子になっている場合は、親プロジェクトで `depup --install --include-pinned --mise sub` を実行します。`sub` にはメンバーのパスを指定します。指定したメンバーを更新し、親の mise lockfile と依存管理ファイルも復元範囲に含めます。

親の uv や mise の管理ファイルが復元を許可した範囲外にあれば、パッケージマネージャーの実行前に停止してメンバーの書き込みを戻します。uv の場合は共有ワークスペースのルートから depup を実行してください。mise の依存管理ファイル（`.mise/locks` など）がシンボリックリンクで範囲外を指す場合も実行前に停止し、範囲外の依存管理ファイルには手を加えません。ポリシーや実行範囲の準備、保存用コピーの取得に失敗した処理でも、確認済みの共有関係は保持し、同じ単位に属する処理をすべて止めます。

マニフェストは、depup が書き込む直前の内容へ戻します。パッケージマネージャーの管理ファイルは、install 前に保存します。`go.mod` や Wrapper properties のように両方が書くファイルでは、マニフェストの書き込み前の内容を優先します。失敗した install が新しく作った既知の lock は削除します。Wrapper のバイナリ、スクリプトの権限、既存のシンボリックリンクの構造も保持します。`node_modules`、`.venv`、`vendor`、`target` などの成果物やキャッシュは戻しません。復元するのは報告できた失敗で、中断やプロセスの強制終了は対象外です。

パッケージマネージャーの実行外で観測した編集や、ファイル・親ディレクトリのシンボリックリンクの差し替えは上書きしません。残った変更を報告し、元の内容を復旧用コピーへ排他的に保存します。保存先と手動で戻す手順を表示し、コピーや権限の復元に失敗した場合も理由を知らせます。install の失敗では、単位のほかのファイルは戻します。互いに合っているのは、実行前のファイルの組だからです。残したファイルは、戻すまで、戻したファイルと合わない可能性があると報告します。lock の検証に失敗した場合は、単位のファイルをすべて残します（[最終の lockfile が age 監査を通らなかったとき](#最終の-lockfile-が-age-監査を通らなかったとき)）。install 中はマニフェストや管理ファイルを編集しないでください。コマンドの実行中に行った編集は、パッケージマネージャー自身の書き込みと完全には区別できません。

depup は復旧用コピーごとに、OS の一時ディレクトリの下に `depup-recovery-*` ディレクトリを作ります。まとめて差し戻した後に元の `Cargo.lock` に戻せなかった場合も同じです。Unix では所有者だけがこのディレクトリにアクセスできます（モード `0700`）。手動で復元できるよう、depup は終了時にもコピーを残します。

Rust と Node の age 監査は復元の前に行い、install に失敗した単位は監査しません。復元する lock を監査が変更しないためです。独立したプロジェクトと、更新のない既存 lock は引き続き監査します。この実行で入った版が lock に残って age 監査を通らなければ、その単位を[最終の lockfile が age 監査を通らなかったとき](#最終の-lockfile-が-age-監査を通らなかったとき)のとおり実行前へ戻し、終了コード 2 にします。実行前から lock にあった版の違反は、終了コード 2 で報告し、解決済みのファイルは残します。Rust の監査が異常中断した場合や選択的復元に失敗した場合は、後述のスナップショット復旧を試みます。install またはその失敗に伴う復元も失敗した場合は、終了コード 1 が優先します。更新がない `--install` では、パッケージマネージャーを再実行しません。

テキストと diff は install 前の書き込みを表示し、その後の標準エラー出力で復元・新規ファイルの削除・手動復旧が必要な変更を知らせます。プロジェクトのファイルが実行前の状態に戻ったかどうかも示します。`--json --install` は、復元と監査後の結果を 1 回だけ出力して flush します。install が失敗しても JSON を出します。競合や lock だけを変える Git 更新を含め、取り消した更新は理由付きで `failed` に入り、`updates` には数えません。戻せなかったファイルがあれば、理由の末尾に `recovery incomplete: some files were kept for manual recovery` が付きます。lock の検証に失敗して単位のファイルをすべて残した場合は、`recovery incomplete: a file changed outside depup, so no file of this install was restored and all were kept for manual recovery` が付きます。

### 最終の lockfile が age 監査を通らなかったとき

age が有効なら、depup は install の後に Cargo と Node の lockfile を監査してから、この実行の変更を残すかどうかを決めます。最終の lockfile が次のどれかに当たると、その install 単位 (1 回の install が共有するマニフェストと lockfile) を実行前の状態へ戻します。

- この実行で入った版 (実行前の lock に無かった版) が残り、公開日が age の条件より新しいか、公開日を確かめられない
- lockfile を確かめられない。`Cargo.lock` や npm/pnpm の lockfile を読めない・一覧できない、Cargo の監査が終わらなかった、実行前の `Cargo.lock` を読めなかった、install の後に `Cargo.lock` が無い、のどれか
- Cargo の差し戻しの後に、depup の監査以外で `Cargo.lock` が変わり、監査した内容をそのまま採用できない

パッケージマネージャーが解決した推移依存も含め、この実行が持ち込むすべての版に age の条件を当てるためです。新しい版を lockfile に残して次のビルドで使われることを防ぎます。Cargo の監査はまず若い版の差し戻しを試み ([Rust の `Cargo.lock` 監査](#rust-の-cargolock-監査))、その後も残る版だけを数えます。

通常の `--install` で Cargo の差し戻しが時間切れになり、今回追加した版に違反や未確認が残ると、depup はその版に依存する直接依存の更新を取り消します。独立した更新があれば、実行前のマニフェストと `Cargo.lock` を基に、その更新だけを一度再試行します。たとえば A の更新で新しすぎる版が入り、B の更新には関係がなければ、B だけを解き直します。再度の age 監査と、有効な場合は OSV 検証を通った更新を残します。取り消した更新は `failed` に入り、終了コードは 2 です。

既存の lock がない場合、Git 依存の更新を含む場合、ほかのジョブと復元単位を共有する場合や、外部の変更を検出した場合は分割しません。再試行で検証に失敗した場合も、単位全体を復元する通常の手順に戻ります。

実行前から lock にあった版は、それだけでは単位を戻しません。終了コード 2 で報告し、更新は残します。公開日を監査しない取得元 (私設レジストリ・Node の Git 依存・ローカル) も、単位を戻す理由にしません。未対応のパッケージマネージャー (Yarn、npm の形式 1) の lockfile は、これまでどおり報告だけします。Node では、実行前の lock の版を install の前に読みます (`pnpm list --lockfile-only` か npm の lock)。読めなければ既存の版と新しい版を区別できないので、条件を満たさない版が 1 つでもあれば単位を戻し、理由にそのことを書きます。

戻し方は install 失敗時の復元と同じです。実行前に保存した内容を書き戻し、install が作った lockfile は削除し、`node_modules` や `target` などのインストール成果物は残します。depup 自身の操作以外で変わったファイルは上書きしません。そのようなファイルが単位に 1 つでもあれば、単位のどのファイルも戻しません。パッケージマネージャーは成功しているので、残したファイルは一緒に書かれた組のままです。マニフェストだけを戻すと、残した lockfile と食い違い、`cargo --locked` などが通らなくなります。変わったファイルはどれもこの実行の変更を残し、元の内容の復旧用コピーを保存します。報告では、復元しなかったことと、ファイルどうしが合っているかを確かめていないことを示します。共有の lock、pnpm workspace、Tauri プロジェクトでつながる単位は一緒に戻します。同じディレクトリにあっても独立した install (`Cargo.toml` の隣の Go モジュールや Gemfile など) の変更は残します。取り消した更新は理由 (`lock verification failed; update canceled: ...`) 付きで `failed` に入り、終了コードは 2 です。戻した後は、パッケージマネージャーをもう一度実行して、インストール成果物を戻した lockfile に合わせてください。

```text
Updates canceled — final lock verification failed
  Cause: Cargo.lock keeps versions this run added that do not pass --age: leaf 1.2.0 (newer than --age)
  Scope: /path/to/project
  restored Cargo.lock
  restored Cargo.toml
  Recovery: project files restored to their state before this run.
  Next: re-run the package manager to align installed artifacts with the restored lockfile.
  Installed artifacts (such as node_modules or target) were retained.
```

pnpm の更新先の不一致 (override や解決の結果、直接依存が別の版のまま残った) は age の失敗ではありません。調べられるようにファイルを残し、終了コード 2 にします。`--install --refresh-lock` の Cargo も、実行前からある版の age 違反だけでは再解決を戻しません。OSV など、追加の検証と復元の条件は[ロックファイルの再解決](#ロックファイルの再解決--install---refresh-lock)を参照してください。

### パッケージマネージャーごとのコマンド

パッケージマネージャーは、install を実行するディレクトリにあるファイルから判定します。検出された pnpm workspace の Node メンバーは、ルートの install と lock の監査を共有します。それ以外は親ディレクトリをたどりません。各言語で、上の行から順に最初に見つかったものを使います。

| 言語 | 判定に使うファイル | 実行するコマンド |
|------|--------------------|------------------|
| Node.js | `pnpm-lock.yaml` | `pnpm install --no-frozen-lockfile` |
| | `yarn.lock` | `yarn install`（`YARN_ENABLE_IMMUTABLE_INSTALLS=false` を付ける） |
| | `bun.lock` / `bun.lockb` | `bun install` |
| | `npm-shrinkwrap.json` / `package-lock.json` | `npm install` |
| | lockfile がない場合: `package.json` の `packageManager`（`npm@…` / `pnpm@…` / `yarn@…` / `bun@…`） | 上記の該当するコマンド |
| | lockfile と認識できる `packageManager` がない場合: `pnpm-workspace.yaml` | `pnpm install --no-frozen-lockfile` |
| | 上記以外で `package.json` と `.yarnrc.yml` がある場合 | `yarn install`（`YARN_ENABLE_IMMUTABLE_INSTALLS=false` を付ける） |
| | 上記以外で `package.json` と `bunfig.toml` がある場合 | `bun install` |
| | 上記以外で `package.json` のみ | `npm install` |
| Python | `uv.lock` | `uv sync` |
| | `poetry.lock` | `poetry lock` の後に `poetry install`（下記） |
| | `requirements.lock` / `requirements-dev.lock` | `rye sync` |
| | `Pipfile.lock` | `pipenv install` |
| | `pyproject.toml` / `requirements.txt` | `pip install -e .` |
| Rust | `Cargo.toml`（`src-tauri/Cargo.toml` を含む） | Cargo workspace のルートで対象を絞って `cargo update` |
| Go | `go.mod` | `go mod tidy` |
| Ruby | `Gemfile` | `bundle install` |
| PHP | `composer.json` | `composer update` |
| Java | `gradlew` | `./gradlew dependencies` |
| | `build.gradle` / `build.gradle.kts` | `gradle dependencies` |
| NuGet | [NuGet](ecosystems.ja.md#nuget) | マニフェストのみ更新。復元は実行しない |
| Swift | `Package.swift` | `swift package resolve` |
| mise | [mise の設定ファイル](ecosystems.ja.md#対象ファイル)のいずれか | `mise install` |

Node の lockfile は、`packageManager` や設定ファイルと食い違っていても優先します。lockfile がない場合の上記の判定は、通常の install・`--only`・`--refresh-lock` で共通です。`packageManager` が未対応または不正な場合は、設定ファイルの判定へ進みます。`mise.toml` のツール一覧は Node のパッケージマネージャーの判定には使いません。`--verbose` では、install の開始前に判定に使ったファイルやフィールドを表示します（例: `pnpm (detected from pnpm-workspace.yaml)`）。

表のファイルがどれもなければ、その言語の install は実行せず、何も表示しません。age フィルターが有効なときは、pnpm・Bun・uv・mise に[待機期間または公開日時の上限](#推移的依存と-age-フィルター)を渡します。`uv sync` には常に `UV_MALWARE_CHECK=1` を付けます（[uv のマルウェアチェック](#uv-のマルウェアチェックpreview)）。

pnpm と Yarn 2 以降は、CI の環境（`CI=true`）では既定で lockfile を変えない install になります。depup は直前にマニフェストを書き換えているので、そのままでは install が必ず失敗します。そのため pnpm には `--no-frozen-lockfile` を、Yarn には `YARN_ENABLE_IMMUTABLE_INSTALLS=false` を渡し、書き換えた指定に合わせて lockfile を更新します（Yarn 1 はこの設定を読みません）。

PHP プロジェクトを `--install` で処理するとき、depup は `composer install` ではなく `composer update` を実行します。`composer install` は既存のロックファイルを再利用するため、depup が直前に `composer.json` へ書いた制約を反映できません。`composer update` で制約を解決し直し、`composer.lock` を更新します。

Poetry のプロジェクトでは、`poetry install` の前に lock を更新します。Poetry 1.8 以降の `poetry install` は、`pyproject.toml` の依存が `poetry.lock` と合わないと失敗するためです。depup は install と同じ実行ファイルと環境で `poetry --version` を実行し、Poetry 2 以降なら `poetry lock`、1.x なら `poetry lock --no-update` を実行します。どちらも lock 済みの版をできるだけ保ちます。版を確かめられないときや lock の更新に失敗したときは、`poetry install` を実行せず、install の失敗としてファイルを元に戻します。

通常の `--install` は、Cargo workspace のルートごとに lockfile を更新します。適用した更新に対応する lock エントリがあれば、更新前の版と取得元を含む `--package <パッケージID>` を Cargo に渡します。リネーム依存には実クレート名を使い、Git ブランチの更新もパッケージ ID で指定します。Git タグが変わった依存や、更新前の lock にない依存は、Cargo が新しい要件に従って解決します。対象のパッケージ ID がなければ `cargo update --workspace` を使います。

Cargo が更新するのは、指定された依存と、その解決に必要な推移依存です。無関係な依存は既存のロック版を維持します。既存の lock がなければ初回の解決になり、読み取れない場合や対象を一意に決められない場合は install の失敗として表示します。全体を解き直す場合は `--install --refresh-lock` を使います。

`--only` と `--install` を併用すると、Composer は `composer update --with-all-dependencies --minimal-changes -- <パッケージ>...` を実行します。選んだパッケージの依存は、ほかの直接依存も含めて必要な場合だけ更新し、互換性が保たれるものは現在の lock の版を維持します。この限定 install には Composer 2.7 以上が必要です。古い版では未対応オプションによる install 失敗を表示し、全体更新へは切り替えません。

composer.lock がない場合は、全体更新で最初の lock を生成します。Composer は `--only` がなければ全体更新し、古い版も引き続き使えます。他のパッケージマネージャーは表のコマンドを使います。

Go では `go mod tidy` で、テストやプラットフォーム固有の import も含めて、ソースコードと `go.mod`・`go.sum` を揃えます。`go.mod` のハッシュに加えてモジュール本体のハッシュも記録し、後続のビルドに必要なチェックサムを揃えます。引数なしの `go mod download` と異なり、不足する間接依存を追加し、使われなくなった依存やハッシュを削除します。`// indirect` コメントが変わるほか、依存先が新しい Go を要求すると `go`・`toolchain` ディレクティブが変わる場合もあります。`vendor/` をコミットするプロジェクトでは、その後に `go mod vendor` で更新してください。tidy が失敗した場合は install 失敗として報告します。

### 推移的依存と age フィルター

age フィルターは、depup がマニフェストに書き込むバージョンを決めるものです。`--install` で解決される推移的依存にも効くかどうかは、パッケージマネージャーによって違います。複数のマニフェストをまとめて解決する install には、更新がなかったメンバーも含めて最も厳しい設定を渡します（[適用される age の優先順位](#適用される-age-の優先順位)）。

| パッケージマネージャー | depup が渡すもの | 推移的依存への効果 |
|------------------------|------------------|--------------------|
| pnpm | 環境変数 `npm_config_minimum_release_age=<分>` と `pnpm_config_minimum_release_age=<分>` の両方 | 対応版の pnpm が解決時に適用し、depup が install 後の lock も監査する。両方の接頭辞で pnpm 10 と pnpm 11 以降に対応する |
| uv | `--exclude-newer <日時>` | uv が依存の解決時に適用する |
| Cargo | なし（`cargo update` のあとに depup が `Cargo.lock` を監査する） | 条件を満たさない crates.io のクレートを depup が差し戻す（[下記](#rust-の-cargolock-監査)） |
| mise | `--minimum-release-age <日時>` と `MISE_MINIMUM_RELEASE_AGE` | 公開日時が分かる前方一致の版を制限する。推移的依存への適用は `npm:`・`pypi:` の未固定依存だけ。完全固定・lock 済みのトップレベルの版には native の制限が効かない |
| npm | なし | package-lock 形式 2/3 の実際の解決版を install 後に検証する |
| Bun | `--minimum-release-age=<秒>` | Bun が新たに解決する推移依存にも適用。基準日時からの経過時間を秒単位で切り上げて渡す |
| Yarn | なし | lock の監査は未対応。age が有効なら終了コード 2 で通知する |
| pip、Poetry、Rye、Pipenv、Go、Bundler、Composer、Gradle、SwiftPM | なし | 適用されない（age フィルターが効くのは直接依存だけ） |

[オーナーとパッケージ名による例外](configuration.ja.md#配布元ごとにオーナーやパッケージを信頼する)では、pnpm・Bun で入れるパッケージに公開 npm 名を指定します。pnpm には `minimumReleaseAgeExclude`、Bun には `--minimum-release-age-excludes` を版の指定も含めて渡します。npm・pnpm のロック監査でも同じ例外を適用します。`mise.toml` の `pnpm` 本体には配布元 `mise` を使い、そのツールだけを対象にします。オーナー指定では、直接依存と既存の pnpm ロックの監査などで所有者を確認できた名前だけをインストール前に渡します。新たな推移依存を確実に許可したいときは `packages` を使ってください。

PyPI のオーナー指定では、直接依存、`uv.lock` と `uv sync --dry-run --no-build` の結果から対象名を集め、PyPI で所有者を確認します。ドライランが失敗した場合も、未確認のパッケージは通常の待機期間を守ります。uv は推移依存も含め、条件を満たす PyPI の版に対して解決時だけ `--exclude-newer-package` を追加します。同期前に選択版と配布ファイルを検査し、OSV とマルウェア検査には通常の設定を適用します。公開者の確認が必要な場合に証明が得られなければ、通常の待機期間を維持します。

uv では age が有効な場合、`uv lock --exclude-newer <日時>`、一時的な cutoff を渡さない `uv lock`、`uv sync --locked` の順に実行します。2 回目の lock で、継続的な cutoff や期間指定も含めて uv 本来の設定へ戻します。生成した lock は、通常の `uv lock --check` や `uv ... --locked` でそのまま利用できます。depup は前後の lock を比較し、グローバル cutoff・その期間表現・今回追加したパッケージ別期限以外の変更を認めません。解決済みのパッケージ・取得元・artifact・ほかの設定が変わった場合や、lock コマンドが失敗した場合は install 失敗として報告し、環境の同期を中止します。管理対象のプロジェクトファイルは実行前の状態へ戻します。選んだ版に cutoff 後の wheel などが追加された場合も対象です。エラーに表示されたパッケージを確認し、追加ファイルが age を満たすまで待つか、プロジェクトの age 設定を見直してください。age が無効な場合は、従来どおり `uv sync` を 1 回だけ実行します。

`--verbose` を付けると、今回使うパッケージマネージャーのうち、age フィルターが直接依存にしか効かないものを通知します。`--no-age` を指定し、プロジェクトと PM 自身のポリシーもない場合は、age の値をどこにも渡さず、Rust と Node の lock の監査も行いません。uv のパッケージ・index 単位の明示例外は uv 自身の仕様に従います。

#### Node の lock の監査

pnpm と npm では、age が有効な `--install` で直接依存・推移依存・開発依存の実際の解決版を検証します。更新がない再実行でも、ほかの install が失敗した場合でも既存 lock を検証します。同じディレクトリにある別の言語の install（`Cargo.toml` の隣の Gemfile など）が失敗した場合も同じです。検証しないのは、失敗して元に戻す単位の lock だけです。lock がなく、install も不要な場合は監査しません。

- pnpm: `pnpm list --depth Infinity --lockfile-only --json` で lock の依存グラフを読みます。共有 workspace はルートと全メンバーを含め、最も厳しい設定を使います。必須依存の欠落や CLI の警告があれば未確認扱いにします。
- npm: 優先される `npm-shrinkwrap.json`、または `package-lock.json` の形式 2/3 の `packages` テーブルを読み、各パッケージと workspace の必須依存の解決先も確認します。
- Bun は依存を解決するときに[待ち期間](https://bun.com/docs/pm/cli/install#minimum-release-age)を適用します。depup は `bun.lock` と `bun.lockb` を監査しません。すでに固定された版は残ります。レジストリに公開日時がない版や `minimumReleaseAgeExcludes` に指定したパッケージは、待ち期間を満たさなくても Bun が採用する場合があります。
- age が有効で Bun の install が必要な場合、書き込み前に `bun install --help` で `--minimum-release-age` への対応を確認します。確認できなければ対象プロジェクトの更新を止めます（終了コード 2）。独立したプロジェクトの更新は続けます。Bun を更新して再実行するか、`--install` を外した後で、対応する Bun を使って案内に出た `bun install --minimum-release-age=<秒>` を実行し、lockfile を更新してください。
- Yarn と npm の形式 1 は、age が有効なら未対応として終了コード 2 で通知します。

取得元が公開 npm レジストリだと確認できるパッケージだけを照会します。pnpm が生成した依存グラフの URL だけを根拠にせず、実際に有効なレジストリ設定も確認します。alias は実パッケージ名を使います。ローカル・workspace・Git 依存は公開日の監査対象外です。private や取得元が不明のレジストリ依存は、その名前を公開 npm へ送らず未確認として報告します。公開日不明、読み込み・照会の失敗、監査中の lock の変更、180 秒の時間切れも終了コード 2 になります。公開日は更新候補のフィルターと別に検証するため、deprecated や latest 以外のロックされた版も確認できます。

`pnpm config get <key> --json` が成功し、標準エラーが空なら、標準出力に基づいてレジストリ設定を判断します。標準出力が空か空白だけの場合、JSON の `null` の場合、引用符なしの `undefined` の場合は未設定とみなします。未設定のキーを照会すると、pnpm 10.11.0 は `undefined` を返します。スコープのレジストリが未設定なら、確認済みの既定レジストリを使います。既定レジストリも未設定なら未確認のままとし、そのパッケージ名を公開 npm へ送りません。

pnpm 10 は `--json` を付けてもレジストリ URL を引用符なしで返す場合があります。JSON として読めないときは、前後の空白を除いた出力が、内部に空白や制御文字を含まない単一の絶対 URL である場合だけ受け付けます。公開レジストリかどうかは JSON の文字列と同じ条件で確認します。不正な出力、コマンドの失敗、標準エラーがある場合は未確認のままとし、そのパッケージ名を公開 npm へ送りません。

Node の監査では lock を書き換えません。違反は実際のロック版・公開日・基準日時を、未確認の依存は理由を常に表示します。PM 自身の age フィルターで新規の解決を制限できる場合も、最後の検証を省略しません。この実行で入った版が条件を満たさなければ、install 単位を実行前の状態へ戻します ([最終の lockfile が age 監査を通らなかったとき](#最終の-lockfile-が-age-監査を通らなかったとき))。

age が有効な `--install` では、更新を書き込む前にも既存の `pnpm-lock.yaml` を監査します。install・最終監査と同じ workspace の共有設定を使い、更新のないメンバーの厳しい設定も含めます。Node 自身に更新がなくても、つながる Node/Cargo install のどちらかに実更新があれば確認します。違反・未確認・lock の読み込みや依存グラフの取得失敗・age 設定の読み込みや解釈失敗があれば、その scope のマニフェストと install を止めます。予定した更新は失敗として数え、終了コード 2 で通知します。独立した scope は処理を続けます。Tauri は共有 Node/Cargo workspace でつながるプロジェクトもまとめて止め、同期した片側だけの書き込みを防ぎます。Cargo の所属判定が失敗した manifest は、成功した Cargo の実行環境から読み取り専用の `locate-project` で再確認します。成功した回答が同じ root を示せば所属を確定し、回答が食い違う場合や成功がない場合は未確認のまま扱います。独立と確認できない Rust と対応する Node を止め、判定エラーの理由を表示します。別の root と確認できた scope は、同じ Node install を共有していなければ続行します。通常の Rust helper の所属が不明なだけでは、確認済みの別 root 同士をつなぎません。停止した Node/Cargo scope は install 後の監査と Cargo lock の差し戻しから除外します。残る独立した Rust プロジェクトでは、確認済みの root で対象を絞って Cargo を実行します。root を判定できなければ、準備の失敗として表示します。確認を通った scope と、更新のない独立した既存 lock の最終監査は維持します。dry-run と `--install` を付けない実行では、この事前監査を行いません。

実際の age 違反がある場合は、手動で作り直すコマンドを表示します。`pnpm clean --lockfile` の後に、`npm_config_minimum_release_age` と `pnpm_config_minimum_release_age` の両方を付けた `pnpm install` を実行する手順です。分数は、固定した基準日時から表示時までの経過期間を計算し、切り上げた値です。時間を置いて実行する場合は、depup を再実行して案内を生成してください。`clean --lockfile` には [pnpm 11 以降](https://pnpm.io/blog/releases/11.0) が必要で、`node_modules` と lockfile を削除します。作り直すと lock 全体を解決し直すため、無関係な依存の版も変わります。depup はこのコマンドを実行せず、age の除外設定も緩めません。違反を確認できていない読み込み・メタデータ・検証の失敗だけでは、clean の手順を案内しません。`--refresh-lock` を付けた場合も、その pnpm の範囲は再解決せず、再解決の結果に `failed` として止めた理由とともに出します。

#### Rust の `Cargo.lock` 監査

通常の `--install` と `--install --refresh-lock` では、最終 lock に新しく入った Git 依存も、推移依存を含めて監査します。実行前と同じパッケージ名・版・取得元・参照・SHA の組は対象外です。新たに解決したコミットやタグが新しすぎる場合や日時を確認できない場合は、[例外](configuration.ja.md#cargo-の-git-依存)に該当しない限り、その単位のマニフェストと lock を元に戻し、終了コード 2 で報告します。

Rust では、最終 `Cargo.lock` の crates.io の版を、無変更の直接依存・推移依存も含めて確認します。まず新しく解決されたクレートの age 違反を、元のマニフェストの制約と install 前の下限が許す範囲で差し戻します。その後、別の読み取り専用の検証で最終 lock の全件を確認します。

```text
⠙ Auditing hyper [██████████████████████▓░░░░░░░] 18/24 (6s)
  . — 1 crate(s) rolled back to satisfy --age:
    hyper 1.11.1 → 1.11.0
```

crates.io API への照会は再試行も含めて 1 秒に 1 回までに抑え、実行中の取得情報は再利用します。差し戻しの時間枠は `Cargo.lock` ごとに 180 秒から始まります。単独の `cargo update --precise` が完了するたびに、かかった時間を 1 回あたり最大 30 秒、全体で 600 秒まで加算します。監査開始時の `cargo metadata` と単独の差し戻しはそれぞれ最長 120 秒です。最終検証には別に 180 秒を確保します。最終検証では、[公式の sparse index](https://doc.rust-lang.org/cargo/reference/registry-index.html) の公開日を最大 8 件並列で取得します。日付がない場合や、若い版に公開者の例外を照合する場合は、レート制限付き API を使います。yank 済みのロック版も公開日を確認します。通常の更新・差し戻し候補からは除外し、以下の最終手段の復元だけ、install 前から lock にあった版を対象にします。未確認が残れば、無変更の再実行でも報告して終了コード 2 にします。既存 lock の読み込み失敗や、install が必要だったのに lock がない場合を成功扱いにしません。lock がない無変更のプロジェクトでは install も lock の監査も行いません。install 前の lock が読めない場合は、安全な下限を確定できないため自動差し戻しも行いません。crates.io 以外のレジストリのクレートは、crates.io で公開日時を調べられないので監査せず、ロックされた版のまま残します。

差し戻し先のバージョンは次のとおりです。

- depup がこの実行で更新した直接依存は、更新結果に表示したバージョンを優先します。このバージョンは、age フィルター・脆弱性チェック・`--max-change` をすでに通っています。
- それ以外のクレートは、同じ semver 系列で age フィルターの条件を満たし、ロックされた版より古い安定版（プレリリースを除く）のうち最新のものです。

どちらの場合も、install 前の `Cargo.lock` にあった同じ semver 系列の利用可能なバージョンより古くはしません。yank 済み・公開日不明などで crates.io の利用可能な版情報に含まれないバージョンは、この下限には使いません。まず、互換性があり age ポリシーを満たす、yank されていない古い版を選びます。

通常の戻し先がなければ、同じ semver 系列の古い安定版が install 前の lock に存在し、crates.io で yank 済みと確認できるかを別途調べます。公開日を確認でき、age の境界日時以前の版だけを復元に使います。この例外では、公開者の免除があっても若い版や日付不明の版を採用しません。これにより、実行前の版が yank 済みであることを理由に、期間を満たす無関係の更新まで取り消されるのを防ぎます。復元した場合は、クレート名と yank 済みの実行前バージョンを常に警告で表示します。実行前の lock にない版を、この例外で新たに入れることはありません。照会の失敗、公開日不明、Cargo の要件との衝突があれば未解消のままにします。最終 age 検証と OSV 照合も引き続き行い、失敗が残る場合は通常の復元処理を行います。

条件を満たすバージョンが利用可能な下限より古いものしかなければ、install 前のバージョンに戻します。install で入った変更だけを取り消すためです。戻した install 前のバージョンも age フィルターの条件を満たさない場合は、未解消の違反として終了コード 2 にし、差し戻した一覧とは別の黄色い行で表示します。

```text
  . — 1 crate(s) returned to the version locked before the install, which is also newer than --age:
    foo 1.50.1 → 1.50.0
```

install 前から lock にあり、install でも変わらなかったバージョンも、すでに lock にあったことを免除の理由にはせず、終了コード 2 にします。depup はこのバージョンより古くしないので、この実行で差し戻せなかったクレートとは別の黄色い枠に並べます。

```text
  . — 1 crate(s) already locked before the install do not satisfy --age (depup never rolls back below a pre-install version):
    toml_datetime 1.1.2+spec-1.1.0
```

`cc` や `syn` などは、`cargo update -p <名前>@<ロックされた版> --precise <古い版>` で 1 件ずつ差し戻します。依存元を依存先より先に処理し、差し戻し対象外のクレートを経由する依存関係も順序に反映します。まとめて解決し直す前に、lock または要求する版が変わったものを 1 件ずつ再試行します。同じ lock と差し戻し先で失敗した試行は繰り返しません。

`wasm-bindgen`・`js-sys`・`web-sys`・`wasm-bindgen-futures`・`wasm-bindgen-test` のように互いを `=` で固定し合うクレート群は、1 件ずつでは差し戻せないことがあります。`--precise` は対象に依存しているクレート（依存元）をロックされた版のまま据え置きますが、依存元の `=` 指定は対象の古い版を許さないからです。群の中に、群内のほかのクレートから依存されていないものが 2 つ以上あると、1 件ずつの差し戻しはどれも衝突します。そこで depup は、衝突したクレートをまとめて解決し直します。

1. ワークスペースの依存解決に必要なものだけを一時ディレクトリに写します。ルートとメンバーの `Cargo.toml`、ビルド対象のソースファイルの代わりに置く空ファイル、`Cargo.lock` です。
2. 写しに一時的な固定用の依存を足し、対象のクレートをまとめて `cargo update` します。依存関係でつながるクレートを 1 つのまとまりとし、大きいまとまりから順に解きます。差し戻せない 1 件がほかのクレートを巻き添えにしないためです。まとまりの中では、最初に全員を差し戻し先のバージョンに固定します。cargo がそれを満たせなければ、まとまりの中のほかのクレートから依存されていないものだけを固定する形、差し戻し先以下の範囲で固定する形の順に試します。
3. 固定を外してロックファイルを整え、プロジェクトの `Cargo.lock` をその結果で置き換えます。
4. プロジェクトで `cargo update --workspace --locked` を実行し、手元の `Cargo.toml` が新しいロックファイルをそのまま受け入れることを確かめます。受け入れられなければ、置き換える前の `Cargo.lock` に戻します。

`Cargo.toml` は一切書き換えません。作業の途中で `Cargo.toml` や `Cargo.lock` が書き換えられた場合は、そちらを優先し、これらのクレートの差し戻しをやめます。確認に失敗したあと元の `Cargo.lock` に戻せなかった場合は、`--verbose` がなくてもその旨と、元の内容を退避した場所を表示します。cargo はプロジェクトのディレクトリで起動するため、写しで依存を解決するときにも、プロジェクトの `.cargo/config.toml`（source replacement など）と `rust-toolchain.toml`（または `rust-toolchain`）がそのまま効きます。

部分的な差し戻しを復元する前に、未解消の age 違反をまとめて解く最終試行を行います。先に成功した差し戻しの到達先も固定します。既存の 60 秒の復旧枠のうち最大 40 秒を使い、失敗時の選択的な復元に 20 秒を残します。元のマニフェストの要件、install 前の下限、最終 age 検証、OSV 照合は引き続き適用します。監査中に外部の変更を観測していれば、この最終試行は行いません。通常の差し戻しの時間が足りなかった場合も、互換な組合せに解決できれば、条件を満たす直接依存の更新を残せます。

未解消の install 直後の版に関連する差し戻しだけが成功した場合は、その部分を install 直後の組み合わせへ戻します。Cargo が同時に版を変更・追加・削除した関連依存も復元の対象です。復元には復旧枠の残り時間を使い、一時ワークスペースで解き直して検証します。関連の判定には install 直後と現在の lock の依存経路を使います。監査の Cargo 操作以外で観測した変更は復元対象から外し、独立した差し戻しの成功と外部の変更を保持します。lock の各エントリは、依存の一覧が指すパッケージで比べ、参照の書き方だけが変わっても変更とはみなしません。Cargo はクレートを動かすと、そのクレートに依存するクレートの参照も書き換えます（`toml` の 2 系列が lock にあると、`"toml 0.9.8"` が `"toml 0.9.5"` になる）。1 つのクレートを差し戻す `cargo update -p <クレート> --precise <バージョン>` は、そのクレートと、前の lock でそこから依存をたどれるクレートを lock から外します。そのため Cargo は、ほかのクレートからそれらへの参照を、版要求の許す範囲で、同じ名前・取得元の別の版へ付け替えることがあります。`windows-sys >=0.52, <0.62` のように semver 系列をまたぐ版要求なら、付け替え先は別の系列にもなります。この書き換えは、監査の操作の変更として扱います。一時ワークスペースで解き直した結果は、元の lock が変わっていないことを確かめてから書き戻します。そのため、差し戻しと無関係なクレートで Cargo が書き換えた参照も含め、差分はすべて depup 自身の変更で、外部の変更とはみなしません。install 直後の lock にない版は導入しません。版や取得元が曖昧な場合は警告を出して復元を止めます。復元した差し戻しは理由付きで表示し、未解消として終了コード `2` になります。復元に失敗した場合も警告を表示します。

復元用の一時的な固定を外すと、不要になった補助依存を Cargo が取り除くことがあります。install 直後の lock で復元済みの対象から到達でき、その補助依存の元の semver 系列が残っていない場合に限り、この除去を許可します。明示的な復元対象は、引き続き install 直後の版に戻る必要があります。

選択的復元では、巻き戻しで追加した別系列の版も再解決対象に含めます。広い版要求が別系列を使い続けることで、一時固定を外すときに主対象の復元先が消えることを防ぎます。更新範囲外の版の保持と、元のマニフェストでの `--locked` 検証は維持します。

選択的な復元の検査でも、一時的な固定によって crates.io の lock が外れたときの、semver 系列をまたぐ参照の付け替えを許可します。消えた辺と追加した辺は、同じパッケージ名・取得元で、個数も一致する必要があります。無関係なパッケージの版とその他のフィールドは保持し、取得元の変更・辺の純増や純減・復元計画外の版の導入は拒否します。解決した lock は引き続き `cargo update --workspace --locked` で検証してから採用します。これにより、有効な Cargo の解決結果を参照の変化だけで拒否し、独立した差し戻しの成功まで取り消すことを防ぎます。

選択的な復元に失敗した場合や、監査の処理が異常中断した場合は、監査開始時の `Cargo.lock` 全体へ戻します。install を実行した場合は、その直後のスナップショットです。この復旧では、独立して成功した差し戻しも取り消します。Cargo の再実行はせず、現在の内容を照合してアトミックに置き換えます。その後に復元した lock を検証し、終了コード `2` を返します。workspace のメンバー一覧、マニフェスト・権限・シンボリックリンクの変更や、Cargo コマンド間の外部編集を検出した場合は上書きしません。監査の Cargo コマンドの実行中に、その操作の範囲外でレジストリや git のパッケージが変わった場合も同じです。選択的な復元でも残すパッケージなので、メッセージにその名前を出します。元の lock を復旧用コピーに保存して場所を知らせ、保存にも失敗すれば理由を表示します。開始時のスナップショットやメンバー候補一覧を用意できなければ、差し戻しを始めずにエラーを報告します。メンバー候補一覧は、Cargo と同じ規則で `[workspace] members` のパターンを展開して作り、パターンの照合に要るディレクトリだけを読みます。そのため、`target/` や `node_modules/` のようにメンバーと関係のないディレクトリの大きさや、読めないディレクトリ・外を指すシンボリックリンクでは失敗しません。候補がないなどの未解消だけが残り、選択的な復元が完了した場合は、独立した差し戻しの成功を保持します。監査の後、この実行で入った版がまだ条件を満たさなければ、install 単位全体を実行前の状態へ戻します ([最終の lockfile が age 監査を通らなかったとき](#最終の-lockfile-が-age-監査を通らなかったとき))。

単独差し戻しの Cargo コマンドが実行されている間は、`Cargo.lock` の編集を避けてください。単独差し戻しは実ファイルへ直接書き込むため、同じ依存範囲への同時編集と Cargo 自身の変更を区別できません。コマンド間に観測した外部変更は復元対象から外します。

まとめて差し戻したクレートも、ほかのクレートと一緒に表示します。

```text
  . — 10 crate(s) rolled back to satisfy --age:
    js-sys 0.3.106 → 0.3.105
    wasm-bindgen 0.2.129 → 0.2.128
    ...
```

解決し直した結果 `Cargo.lock` から外れたクレートは `tokio 1.53.1 → removed` のように表示し、差し戻した件数に含めます。また、1 件ずつでもまとめてでも、差し戻すと別の新しいバージョンが `Cargo.lock` に入ることがあります。depup はそれも監査して差し戻し、これを決まった回数まで繰り返します。

共有ワークスペースの lock には、対象メンバーの最も厳しい設定と、全メンバーに共通する公開者の例外だけを使います。lock の版がキャッシュ済みのレジストリ情報にない場合は、情報を 1 回取り直します。公開日不明、lock の読み込み・解析失敗、差し戻し失敗、監査未完了が残ると終了コードは `2` になります（install 失敗もある場合は `1` が優先）。それがこの実行で入った版にかかわる場合は、install 単位も実行前の状態へ戻します。install 前の版へ戻しても、その版が age を満たさなければ未解消として扱います。

差し戻したと数えるのは、`Cargo.lock` が実際に変わったときだけです。`cargo update` の終了コードを信じず、毎回ロックファイルを読み直して確かめます。最後の報告も、監査を終えた時点のロックファイルの状態から組み立てます。差し戻した結果は常に表示します。差し戻せなかったクレート、公開日時を取得できなかったクレート、時間の上限で確認できなかったクレートも、`--verbose` なしで名前・試行時に要求した差し戻し先・理由を表示します。

```text
  . — 2 crate(s) could not be rolled back to satisfy --age:
    foo (2.1.3; requested: 2.1.2): cargo update failed: <cargo のエラー>
    bar (1.0.2): no older version satisfies --age
  . — 1 crate(s) could not be checked against --age:
    example (1.0.0): release date unavailable
  . — age audit stopped after 180s; 3 crate(s) left unchecked
```

`--verbose` を付けると、監査の開始時に `Enforcing --age on registry crates in Cargo.lock...` と表示します。失敗の理由は通常出力でも表示します。

```text
  . — 2 crate(s) could not be rolled back to satisfy --age:
    foo (2.1.3): Cargo.toml requires `^2.1.3`, which excludes every version that satisfies --age
    bar (1.0.2): cargo update failed: <cargo のエラー>
```

| 理由 | 意味 |
|------|------|
| `Cargo.toml requires ...` | バージョン指定が、age フィルターの条件を満たすバージョンをすべて除外している |
| `no older version satisfies --age` | ロックされた版より古いバージョンに、条件を満たすものがない |
| `cargo update failed: ...` | cargo が差し戻しを受け付けなかった（続けて cargo のエラーを表示する） |
| `not attempted: ...` | 繰り返しの回数か時間の上限に達したため、差し戻しを試さなかった |
| `release date unavailable` | 公開日時を取得できず、条件を満たすか確認できなかった |

install 前から lock にあったバージョンは、これらの理由とは別の枠（前述）に並べます。

監査に未解決の問題が残る場合は終了コード `2` になります。

Rust のプロジェクトで `--install` を実行したあとは、更新結果に表示したバージョンと、`Cargo.lock` に入ったバージョンも突き合わせます。両者が違えば、黄色で注記します。この注記は、`--verbose` がなくても、age フィルターが無効でも表示します。

```text
  ./Cargo.toml — 1 update(s) locked at a different version than shown:
    wasm-bindgen 0.2.127 → 0.2.128 (locked: 0.2.129)
```

たとえば、`--max-change` や脆弱性チェックのために depup が古いバージョンを選んだのに、`cargo update` が `^` の条件を満たすより新しいバージョンをロックした場合がこれにあたります。

### uv のマルウェアチェック（preview）

Python プロジェクトで `--install` が `uv sync` を呼び出すとき、depup は環境変数 `UV_MALWARE_CHECK=1` を常に付けます。これで有効になるのは [uv の preview 版マルウェアチェック機能](https://astral.sh/blog/uv-audit)です（`uv audit` と同時に発表されましたが、`uv audit` コマンドとは別の機能です）。`uv sync` / `uv add` などの sync 操作のたびに、uv はロック済みの依存解決結果を OSV のマルウェア勧告（MAL advisories）と照合し、マルウェアが見つかれば、悪意のあるパッケージが実行される前に sync を中断します。

- 常に有効で、有効化のためのフラグは不要です。
- この機能に対応していない古い uv では環境変数が無視されるだけなので、常に有効にしても既存環境のビルドは壊れません。
- Astral はこの機能を preview と位置づけており、将来挙動が変わる可能性があります。
- 検査は uv 側で実行されます。マルウェアが見つかると uv が sync をエラーで終了し、depup も install の失敗として終了コード 1 で終わります。

## 更新されないとき

通常のテキスト出力ではスキップの件数を表示し、OSV で更新を止めた依存と Cargo の要求で据え置いた依存には詳細も付けます。`--verbose` を付けると、すべてのスキップを理由ごとに一覧できます。

| 理由 | 意味 | 参照先 |
|------|------|--------|
| `latest` | フィルターを通った候補の中に、現在より新しいバージョンがなかった。新しいリリースがあっても、公開から日が浅い、プレリリースである、範囲の上限を超える、のどれかに当たれば `latest` になる | [更新候補の絞り込み](#更新候補の絞り込み)、[範囲の上限と下限](#範囲の上限と下限) |
| `no eligible update without known vulnerabilities` | OSV で更新可能な版をすべて除外した。除外した版、マニフェストの比較基準の脆弱性、見つかれば age 待ちの安全な版を表示する | [脆弱性チェック](#脆弱性チェックosvdev) |
| `newer than --age` | 確認できた現在版の公開日が適用される age の境界より新しく、公開者の免除にも該当しない。更新先は選ばれていない | [age フィルター](#age-フィルター) |
| `pinned` | 固定指定なので、レジストリに問い合わせていない | [固定指定と `--include-pinned`](#固定指定と---include-pinned) |
| `max-change=<LEVEL>` | 新しいバージョンはあるが、すべて `--max-change` の上限を超えている | [更新幅の制限](#更新幅の制限--max-change) |
| `excluded` / `not in --only` | `--exclude` で除外した、または `--only` に含まれていない | [オプション](cli-reference.ja.md#オプション) |
| `no suitable version` | フィルターを通るバージョンが 1 つもない（例: 現在版と、それより新しいリリースがどちらも age の基準より新しい） | [更新候補の絞り込み](#更新候補の絞り込み) |
| `held at <MAJOR.MINOR> for Tauri sync` | 新しい major.minor の版を選んだが、Tauri の組の反対側 (npm のパッケージか `tauri` crate) がその系列に届かないので、両側を揃えるために今の版に据え置いた | [Tauri バージョン同期](ecosystems.ja.md#tauri-バージョン同期) |
| `held by Cargo requirements` | フィルターを通る新しい版がどれも、同じ Cargo workspace でその crate に課された要求と衝突した。ほかの直接依存が持ち込む公開版の完全一致の要求か、同じ crate の別の宣言の要求のどちらか。今の要求に据え置いた | [直接依存どうしの要求](ecosystems.ja.md#直接依存どうしの要求) |
| `parse error: ...` | 制約は読み取れたが、安全に書き換えられない（例: `parse error: constraint cannot be updated safely`）。ラベルに反してマニフェスト自体は正しく解析できており、終了コードも変わらない | [自動更新しない制約](#自動更新しない制約) |
| `fetch failed: ...` | バージョンの取得に失敗した（レジストリのエラーや `git ls-remote` の失敗など）。終了コードが変わるかどうかは原因による | [終了コード](cli-reference.ja.md#終了コード) |

表の理由はテキスト出力の表記です。`--verbose` を付けた `--json` の出力では、同じ理由が `already_latest`、`current_version_too_recent`、`pinned`、`change_level_limited: <LEVEL>`、`excluded`、`not_in_only_list`、`no_suitable_version`、`tauri_sync: <MAJOR.MINOR>`、`cargo_requirement`、`parse_error: ...`、`fetch_failed: ...` と表記されます。`cargo_requirement` は `known_vulnerabilities` と同じく `--verbose` がなくても一覧に出し、`cargo_requirement` オブジェクトを付けます。`candidate` は depup が最初に選んだ版、`requirements` はその版を外した要求の一覧です。同じ理由で更新先を下げた更新も、`updates` の項目に同じオブジェクトを付けます。条件に合う新しい候補の公開日が不明な場合は `release_date_unknown: <VERSION>` です。日付付きの古い候補だけが残り、それらが `--max-change` の許容範囲から外れる場合にも、日付不明の新しい候補をこの理由で報告します。Swift の依存で公開日の取得が上限に達した場合は `release_date_unchecked: <VERSION>` (テキスト出力では `release date lookup limit reached; <VERSION> and older not checked`) です。

verbose のスキップ一覧に付く日付は、現在版自身の公開日です。古い候補の日付は使いません。現在版の日付が不明、別表記の対応が曖昧、または wildcard・prefix の浮動指定の場合は、日付を表示しません。レジストリの版にだけ build metadata が付いている場合 (crates.io の `toml` は `1.2.0+spec-1.1.0` で公開され、Cargo.toml には `1.2.0` と書く) は、build metadata を除いた優先順位が同じ唯一の版を現在版とみなします。

```text
  1 newer than --age:
    library              2.0.0  (2024/05/30 12:00)
  1 latest:
    undated-library      1.0.0
```

行末に `✗ failed: 理由`（色なしでは `[failed: 理由]`）が付いた更新の行は、depup が見つけたもののマニフェストへ書き込めなかった更新です。書き込み先が曖昧で拒否した場合などがこれにあたります（[書き込みの共通原則](#書き込みの共通原則)を参照）。更新ではなく失敗として数え、終了コードは `2` になります。理由は各行の末尾に表示し、複数行なら改行や連続する空白をまとめて1行にします。install 失敗後に取り消した更新も、同じ形式で理由を表示します。install の失敗時の終了コードは `1` です。

依存が出力にまったく現れない場合、depup はその宣言を対象外にしています。ファイル・セクション・宣言の書き方が対応しているかを、[エコシステム別の詳細](ecosystems.ja.md#エコシステム別の詳細)で確認してください。`--node` のように言語を指定した場合、指定していない言語のマニフェストは解析しません（pnpm・Bun・mise の age 設定だけは読み取ります）。マニフェストは更新されたのに install が失敗した場合は、[パッケージマネージャーの実行](#パッケージマネージャーの実行--install)を参照してください。
