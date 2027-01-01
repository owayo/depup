# 設定

共通の設定を `~/.config/depup/config.toml` に、例外の絞り込みと mise の更新幅を `.depup.toml` に、モノレポで処理するディレクトリを `.depup` に書きます。プロジェクト設定と `--age` の関係は「[適用される age の優先順位](usage.ja.md#適用される-age-の優先順位)」を参照してください。

## グローバル設定ファイル

`--dry-run` と `--audit-lock` では既存の設定を読み込み、設定ファイルを新規作成しません。depup はどちらのオプションも付けずに初めて実行したときに、デフォルトの設定を説明コメント付きで書いた `~/.config/depup/config.toml` を作成します。既存のファイルは上書きしません。値を編集すると、すべてのプロジェクトに共通するデフォルトを変えられます。1 回の実行だけ変えたいときは、コマンドラインのオプションを使います。オプションは設定ファイルの値より優先されます（[更新候補の絞り込み](usage.ja.md#更新候補の絞り込み)の各節にある優先順位を参照）。

パスはどの OS でも、ホームディレクトリの下の `.config/depup/config.toml` です。Windows なら `%USERPROFILE%\.config\depup\config.toml` になります。

次の例は生成される雛形の内容です（実際のファイルのコメントは英語です）。

```toml
# depup のグローバル設定
# https://github.com/owayo/depup
#
# depup は --dry-run と --audit-lock のどちらも付けずに初めて実行したときにこのファイルを作ります。
# 下の値を編集すると、depup の組み込みデフォルトを上書きできます。

# depup を実行するたびに適用する age フィルターのデフォルト。
# --age と同じ書式: Nd（日）、Nw（週）、Nm（か月）。
# 実行ごとに --age <DURATION> で上書き、または --no-age で無効化できます。
age = "1w"

# --submodule-tags で GitHub Release がないときに Git の日時を使います。
# Git の日時は過去に設定でき、push より前の場合もあります。既定では無効です。
# submodule_tag_age_fallback = true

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

# 配布元ごとの待機期間の例外。どちらか一方だけでも指定できます。
# owners では現在の所有者全員を照合します。詳細は docs/configuration.ja.md を参照してください。
# [age_exempt.pypi]
# owners = ["example-dev"]
# packages = ["example-package", { name = "another", version = "1.2.3" }]
#
# [age_exempt.mise]
# packages = ["pnpm"]
```

ファイルにないキーには、組み込みデフォルト（`age = "1w"`、`osv = true`、`osv_risk_tradeoff = true`、`max_change` の制限なし）が使われます。ファイルを作成・読み込み・解析できない場合は、警告を表示して組み込みデフォルトを使います。ファイルは UTF-8 のテキストで書いてください。UTF-8 でないファイル（Windows PowerShell 5.1 の `>` が書く UTF-16 など）も同じく警告します。値が不正なキー（`age = "abc"` など）は、警告を表示したうえで、そのキーだけを組み込みデフォルトに戻します。

既存の設定ファイルに `osv_risk_tradeoff` がなくても、脆弱性を修正する更新は、脆弱性が残る場合も条件付きで許可します。件数の数え方と比較基準は「[脆弱性チェック](usage.ja.md#脆弱性チェックosvdev)」を参照してください。

[GitHub Actions](ecosystems.ja.md#github-actions) にもグローバル設定の `patch` 制限が適用されます。メジャー更新を許可するときは、コマンドラインで `--max-change major` を指定してください。ワークフローの参照には公開者による age の例外を適用しません。

### GitHub Release がないサブモジュールのタグ

GitHub Release がない[サブモジュールのタグ](ecosystems.ja.md#git-サブモジュール)に Git の日時を使うには、`~/.config/depup/config.toml` の**最初のテーブルより前**に次の行を追加します。

```toml
submodule_tag_age_fallback = true
```

既定は `false` です。すべてのプロジェクトの `--submodules --submodule-tags` に適用されます。待機期間の長さは変わりません。ブランチの追跡、Cargo の Git 依存、Swift、GitHub Actions には影響しません。

Git の日時は作成者が過去に設定できます。古いコミットに今日付けた軽量タグが、すぐに更新対象になることもあります。これらの日時を信頼できる場合にだけ有効にしてください。

型を間違えて `"true"` のような文字列を指定すると、警告を出してこのオプションだけを無効にします。Rust からこの設定を使う場合は、`GlobalConfigFile::load()` の戻り値を `Orchestrator::with_config_file` に渡します。従来の `GlobalConfig` は共通設定だけを扱います。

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

例外が外すのは公開期間の制限だけです。ピン留め、バージョン範囲、プレリリースの扱い、`--max-change`、OSV チェックは引き続き適用します。プロジェクトに明示された `minimumReleaseAge` は優先され、グローバルの例外を無効にします。

候補選択、Tauri の同期、`--install` 後の Rust lockfile 監査で同じ設定を使い、推移依存のクレートにも適用します。例外で更新する場合はテキスト出力に根拠を表示し、JSON 出力には `identity` と `evidence` を持つ `age_exemption` オブジェクトを追加します。

## 配布元ごとにオーナーやパッケージを信頼する

`~/.config/depup/config.toml` に、待機期間を免除したい配布元だけを書きます。たとえば、PyPI と crates.io の両方で `owayo` が単独所有するパッケージを信頼する設定です。新しいパッケージも自動で対象になります。

```toml
[age_exempt.pypi]
owners = ["owayo"]

[age_exempt.crates-io]
owners = ["owayo"]
```

特定のパッケージだけなら `packages` を使います。同じ配布元で両方を使う場合は、次のように一つの表にまとめます。

```toml
[age_exempt.pypi]
owners = ["owayo"]
packages = ["foo", { name = "bar", version = "1.2.3" }]

[age_exempt.mise]
packages = ["pnpm"]

[age_exempt.npm]
packages = ["@team/widget"]
```

- `owners` は現在のオーナーが1人以上いて、**全員**がその配布元のリストに入っている場合だけ許可します。PyPI と RubyGems では、メンテナーも新しい版を公開できるため、現在のメンテナー全員をリストに含める必要があります。共同所有者やメンテナーが増えた場合は次回の確認で判定が変わります。所有者が不明、一覧が空、応答が不完全な場合は通常の待機期間を守ります。
- `packages` は独立した許可です。例ではオーナーにかかわらず `foo` の全版と `bar` の `1.2.3` を許可します。将来の所有者の版も含みます。`owners` による許可を特定の版に絞る場合は、後述のプロジェクト設定を使います。
- 現在の所有者と過去の版を公開した人は異なることがあります。公開者の確認が必要なら、該当パッケージには[公開者の設定](#確認済みの公開者による-age-の例外)だけを使います。すべての例外は age だけに作用し、OSV、ピン留め、版の制約、プロジェクトで明示した待機期間は維持します。

### Cargo の Git 依存

GitHub 上の `owayo` の全リポジトリと、個別に指定した `rust-lang/cargo` を信頼する例です。GitHub 以外は `git` に URL を指定します。

```toml
[age_exempt.github]
owners = ["owayo"]
packages = ["rust-lang/cargo"]

[age_exempt.git]
packages = ["https://git.example.org/team/lib.git"]
```

`owners` は GitHub API で現在の所有者とリポジトリ名を確認してから適用します。`packages` はリポジトリ単位なので、そこに含まれるすべてのクレートが対象です。タグだけを許可する場合は `packages = [{ name = "rust-lang/cargo", version = "v1.2.3" }]` と書きます。ハッシュ指定やブランチでは `version` に解決後の完全な SHA を指定します。

従来の `[age_exempt]` の `github = ["example-dev"]` は公開者などの許可として引き続き使えます。上の表と併用する場合はその行を削除し、`[age_exempt.github]` に `publishers = ["example-dev"]` を加えてください。公開者の許可だけで Cargo の Git 依存に例外が広がることはありません。

### オーナーの確認方法

| 配布元 | `owners` に指定する名前 |
|---|---|
| `pypi` | [PyPI](https://docs.pypi.org/api/json/#ownership) の `Owner` と `Maintainer` 全員のユーザー名。所有組織は `org:pypa` の形式で別に指定 |
| `crates-io` | [所有者一覧](https://doc.rust-lang.org/cargo/reference/registry-web-api.html#owners-list)のログイン名。チームは `github:org:team` の完全な名前 |
| `npm` | [npm owner](https://docs.npmjs.com/cli/commands/npm-owner/) のアカウント名。レジストリが返すパッケージ全体の `maintainers` を使用 |
| `rubygems` | [RubyGems](https://guides.rubygems.org/rubygems-org-api/) の `owner` と `maintainer` 全員の `handle` |
| `packagist` | [Packagist](https://packagist.org/apidoc) のパッケージの全 `maintainers` のユーザー名 |
| `go`、`swift`、`github-actions`、`github` | [GitHub API](https://docs.github.com/en/rest/repos/repos#get-a-repository) で取得元と一致した現在の所有者。Go は `github.com/owner/repo` 配下のモジュールが対象 |
| `mise` | `github:owner/repo` と `ubi:owner/repo` の GitHub 所有者。`npm:`、`cargo:`、`pipx:`、`gem:`、`go:` は対応する配布元の `owners` を使用 |

npm、RubyGems、Packagist は名前の大文字・小文字を区別します。ほかは区別しません。作者欄やリポジトリ欄、スコープの名前だけから所有者を推測しません。Maven、Gradle、GitHub 以外の Go、mise の短縮名や取得元が不明なオプション付きツールでは `packages` を使います。

### パッケージの指定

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
| `github` | Cargo の Git 依存の `owner/repo`。大文字・小文字を区別しない |
| `git` | GitHub 以外のリポジトリ URL と完全一致。認証情報やクエリは含めない |
| `github-actions` | アクションや再利用ワークフローの `owner/repo`。版は先頭の `v` も含む実際のタグ名 |

### プロジェクトで範囲を絞る

`.depup.toml` に同じ形式で `packages` だけを書きます。指定すると、そのプロジェクトでは列挙した配布元・パッケージ・版だけが、利用者の許可の範囲内で対象になります。親と子の両方に指定があれば共通の範囲に絞ります。空の `[age_exempt]` で全例外を無効にできます。プロジェクトから信頼を追加することはできません。名前と版は完全一致で、ワイルドカードや範囲は使えません。

### PyPI の公開者を確認する場合

グローバル設定に GitHub の所有者を、プロジェクト設定に配布名を書きます。公開者の確認を必須にする場合は、同じパッケージをグローバルの `packages` や `owners` の対象に含めないでください。含めると、公開者にかかわらず許可されます。

```toml
# ~/.config/depup/config.toml
[age_exempt]
github = ["pypa"]
```

```toml
# .depup.toml
[age_exempt.pypi]
packages = [{ name = "sampleproject", version = "4.0.0" }]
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
