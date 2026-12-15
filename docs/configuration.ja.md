# 設定

共通の設定を `~/.config/depup/config.toml` に、例外の絞り込みと mise の更新幅を `.depup.toml` に、モノレポで処理するディレクトリを `.depup` に書きます。プロジェクト設定と `--age` の関係は「[適用される age の優先順位](usage.ja.md#適用される-age-の優先順位)」を参照してください。

## グローバル設定ファイル

depup は初回実行時に、デフォルトの設定を説明コメント付きで書いた `~/.config/depup/config.toml` を作成します。既存のファイルは上書きしません。値を編集すると、すべてのプロジェクトに共通するデフォルトを変えられます。1 回の実行だけ変えたいときは、コマンドラインのオプションを使います。オプションは設定ファイルの値より優先されます（[更新候補の絞り込み](usage.ja.md#更新候補の絞り込み)の各節にある優先順位を参照）。

パスはどの OS でも、ホームディレクトリの下の `.config/depup/config.toml` です。Windows なら `%USERPROFILE%\.config\depup\config.toml` になります。

次の例は生成される雛形の内容です（実際のファイルのコメントは英語です）。

```toml
# depup のグローバル設定
# https://github.com/owayo/depup
#
# このファイルは初回実行時に自動生成されます。
# 下の値を編集すると、depup の組み込みデフォルトを上書きできます。

# depup を実行するたびに適用する age フィルターのデフォルト。
# --age と同じ書式: Nd（日）、Nw（週）、Nm（か月）。
# 実行ごとに --age <DURATION> で上書き、または --no-age で無効化できます。
age = "1w"

# 更新候補を OSV.dev の脆弱性データベースで照会し、
# 既知の脆弱性がない版を優先します（デフォルトで有効）。
# ネットワーク接続が必要です。API エラー時は元の候補を採用します。
# 実行ごとに --osv / --no-osv で上書きできます。
osv = true

# 既存の脆弱性を修正できる場合は、新しい Medium／Low を条件付きで許可します。
# 新規 Medium の件数は、解消する Medium 以上の件数まで。
# 新規 Medium と Low の合計は、解消する重大度が判明した問題の件数まで。
# 新規 High・Critical・重大度不明・マルウェアは例外の対象外です。
# false または --no-osv-risk-tradeoff で、既知の脆弱性がある候補をすべて除外します。
osv_risk_tradeoff = true

# 許容するバージョン変更の上限。
# "patch"（patch のみ）、"minor"（patch と minor）、
# "major"（デフォルト。すべて許可）のいずれかを指定します。
# 実行ごとに --max-change <LEVEL> で上書きできます。
# max_change = "minor"

# 確認済みの GitHub の身元で公開された版を、公開期間の制限から除外します。
# 自己申告の repository URL は根拠にしません。詳細は docs/configuration.ja.md を参照してください。
# [age_exempt]
# github = ["example-dev"]
# packages = [{ source = "mise", package = "pnpm", version = "10.30.1" }]
```

ファイルにないキーには、組み込みデフォルト（`age = "1w"`、`osv = true`、`osv_risk_tradeoff = true`、`max_change` の制限なし）が使われます。ファイルを作成・読み込み・解析できない場合は、警告を表示して組み込みデフォルトを使います。ファイルは UTF-8 のテキストで書いてください。UTF-8 でないファイル（Windows PowerShell 5.1 の `>` が書く UTF-16 など）も同じく警告します。値が不正なキー（`age = "abc"` など）は、警告を表示したうえで、そのキーだけを組み込みデフォルトに戻します。

既存の設定ファイルに `osv_risk_tradeoff` がなくても、脆弱性を修正する更新は、脆弱性が残る場合も条件付きで許可します。件数の数え方と比較基準は「[脆弱性チェック](usage.ja.md#脆弱性チェックosvdev)」を参照してください。

[GitHub Actions](ecosystems.ja.md#github-actions) にもグローバル設定の `patch` 制限が適用されます。メジャー更新を許可するときは、コマンドラインで `--max-change major` を指定してください。ワークフローの参照には公開者による age の例外を適用しません。

## 確認済みの公開者による age の例外

通常の待機期間を維持し、指定した GitHub アカウントだけを例外にするには、グローバル設定に次のように書きます。

```toml
age = "2w"

[age_exempt]
github = ["example-dev", "example-org"]
```

既定では例外は空です。ログイン名を完全一致で照合し、大文字・小文字は区別しません。不正な名前は警告して除外します。`age_exempt` テーブルの形式やキーが不正な場合も、例外だけを無効にし、他の設定は維持します。

対応する根拠は、crates.io の版ごとの公開者情報（GitHub ログイン名の一致が確認された `published_by`、または GitHub Trusted Publishing）と、Go・Swift の GitHub 取得元です。パッケージ名、別レジストリの同名アカウント、現在のクレート所有者一覧、自己申告の repository URL からは GitHub の身元を判断しません。PyPI では、後述のとおりプロジェクトで指定したパッケージについて公開者を確認できます。

例外にした owner の Swift の依存では、タグの公開日を取得しません。

例外が外すのは公開期間の制限だけです。ピン留め、バージョン範囲、プレリリースの扱い、`--max-change`、OSV チェックは引き続き適用します。プロジェクトに明示された `minimumReleaseAge` は優先され、グローバルの例外を無効にします。Git 依存は従来から公開期間の制限対象外です。

候補選択、Tauri の同期、`--install` 後の Rust lockfile 監査で同じ設定を使い、推移依存のクレートにも適用します。例外で更新する場合はテキスト出力に根拠を表示し、JSON 出力には `identity` と `evidence` を持つ `age_exemption` オブジェクトを追加します。

## 配布元とパッケージ名による age の例外

`~/.config/depup/config.toml` で、信頼する配布元とパッケージ名を組にして指定します。`version` を省略すると、将来の管理者が公開する版も含め、ほかの更新条件を満たす全版に適用します。`github` の設定とは独立した許可です。対象を限定したい場合は版を明記してください。

```toml
[age_exempt]
packages = [
  { source = "mise", package = "pnpm", version = "10.30.1" },
  { source = "npm", package = "@team/widget" },
  { source = "pypi", package = "miwake", version = "26.12.114" },
  { source = "github-actions", package = "actions/checkout", version = "v5.0.0" },
]
```

| 配布元 | パッケージの指定 |
|---|---|
| `npm` | スコープを含む公開 npm 名。pnpm・Bun で入れるパッケージも対象 |
| `pypi` | extras を除いた配布名。`A_B`、`a.b`、`a-b` は同じ名前として照合 |
| `crates-io` | 別名で参照する場合も公開時のクレート名 |
| `go` | `/v2` などを含むモジュールパス。版の先頭の `v` は保持 |
| `rubygems` | gem 名 |
| `packagist` | `vendor/package`。版の先頭の `v` は除く |
| `maven-central`、`google-maven`、`gradle-plugins` | 設定順でその版を最初に掲載したリポジトリの `group:artifact` |
| `gradle` | `gradle:wrapper` |
| `swift` | GitHub の `owner/repo`。版は `1.2.0` のように正規化した値 |
| `mise` | バックエンドやオプションを含むツールのキー。`pnpm` と `npm:pnpm` は別扱い |
| `github-actions` | アクションや再利用ワークフローの `owner/repo`。版は先頭の `v` も含む実際のタグ名 |

プロジェクトで範囲を絞る場合は `.depup.toml` の `[age_exempt]` に `packages` を書きます。パッケージ指定と公開者指定の両方に適用され、空配列で全例外を無効にできます。親と子に指定があれば両方が許可した版だけが対象です。プロジェクト側から信頼するパッケージやアカウントを追加することはできません。名前と版は完全一致で、ワイルドカードや範囲は使えません。明示された待機期間が優先されます。

### PyPI の公開者を確認する場合

グローバル設定に GitHub の所有者を、プロジェクト設定に配布名を書きます。公開者の確認を必須にする場合は、同じパッケージをグローバルの `packages` に書かないでください。そちらに書くと、公開者にかかわらず許可されます。

```toml
# ~/.config/depup/config.toml
[age_exempt]
github = ["pypa"]
```

```toml
# .depup.toml
[age_exempt]
packages = [{ source = "pypi", package = "sampleproject", version = "4.0.0" }]
```

[PyPI の Integrity API](https://docs.pypi.org/api/integrity/) が返す検証済みの証明について、公開元リポジトリと各ファイルの名前・SHA-256 を照合します。署名の検証は PyPI に委ねます。撤回されていない全ファイルで同じリポジトリを確認できなければ、通常の待機期間を適用します。uv の一時的な期限は最後のファイルの公開時刻から決めるので、後から公開された Windows 用 wheel も対象です。同期前にロックされたファイルの URL とハッシュを確認します。

テキストには例外の根拠を、JSON には更新やワークフロー参照ごとの `age_exemption` と、監査したロックで例外を適用した `lock_age_exemptions` を出します。パッケージマネージャーごとの範囲は[推移的依存と age フィルター](usage.ja.md#推移的依存と-age-フィルター)を参照してください。

## mise のツールごとに更新幅を設定する

mise のツールを宣言したプロジェクトに `.depup.toml` を置きます。`mise.toml` や `.tool-versions` を使う場合は同じディレクトリ、`.config/mise/config.toml` を使う場合はプロジェクトのルートです。

```toml
[mise.max_change]
python = "patch"
```

Python が `3.14.10` なら、条件を満たす最新の `3.14.x` まで更新します。ほかの mise ツールや Python パッケージには各々の更新設定が適用されます。キーには mise に宣言したツール名をそのまま書きます。`"core:python"` のような名前は引用符で囲みます。値は `patch`、`minor`、`major` から選べます。モノレポでは各 mise プロジェクトが自身の `.depup.toml` を読みます。

通常実行、`--dry-run`、`--install` に同じ設定を使います。次の Python マイナー版を試すときは `depup --mise --only python --max-change minor --dry-run` で候補を確認し、`--dry-run` を外して適用します。CLI で指定した更新幅はプロジェクト設定より優先されます。ツールの設定を省略すると、グローバル設定の更新幅を使います。

## `.depup` 設定ファイル

複数のサブディレクトリを持つモノレポでは、プロジェクトのルートに `.depup` ファイルを作成し、追加で処理するディレクトリを列挙できます。

```text
# .depup
gui       # フロントエンドアプリ
api       # バックエンド API
shared    # 共有ライブラリ
```

ルートディレクトリで `depup` を実行すると、ルート自体と列挙したすべてのディレクトリの依存関係をまとめて更新します。バージョン情報はキャッシュされるため、同じパッケージを取得するのは 1 回だけです。mise の候補はディレクトリと age ごとに異なるため、mise 自身のキャッシュを使います。

`--install` を指定した場合は、更新したマニフェストを含む対象ディレクトリのうち最も深いもので、パッケージマネージャーの install を実行します。入れ子になったアプリの install は、リポジトリのルートではなく各アプリのディレクトリで行われます（[パッケージマネージャーの実行](usage.ja.md#パッケージマネージャーの実行--install)）。

列挙した各ディレクトリは、実行ルートまでの祖先にある明示 age を継承します。候補選択では兄弟の設定を混ぜません。install や Cargo ワークスペースの lock を共有する場合は、対象メンバーの最も厳しい設定を使います。「[適用される age の優先順位](usage.ja.md#適用される-age-の優先順位)」を参照してください。

`.depup` の書式は次のとおりです。

- `#` 以降はコメント（行頭・行末のどちらでも可）
- 空行は無視
- パスは `.depup` ファイルの配置ディレクトリからの相対パス
- 絶対パス、`..` を含むパス、`.depup` の配置ディレクトリの外を指すシンボリックリンクが 1 行でもあると、警告を出して `.depup` 全体を無視（`.depup` がない場合と同じく、ルートと自動検出されるワークスペースを処理）
- 存在しないディレクトリは警告して無視
- UTF-8 のテキストで書く。先頭の UTF-8 の BOM は読み飛ばす。UTF-8 として読めないファイル（Windows PowerShell 5.1 の `>` が書く UTF-16 など）と読み込めないファイルは、無効な行があるときと同じく警告を出して `.depup` 全体を無視
