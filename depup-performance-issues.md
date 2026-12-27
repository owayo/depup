# depup の性能改善候補 30件

[owayo/depup](https://github.com/owayo/depup) の [c5a3605](https://github.com/owayo/depup/tree/c5a36053e7263d92b6f1a0add5928df063ff838b) を調査し、起票時に [3f88443](https://github.com/owayo/depup/tree/3f88443cd305b3db6a06a0f69694adf53a6dfdb9) の変更と既存の Issue 204件を確認した。[GitHub に登録した30件](https://github.com/owayo/depup/issues?q=is%3Aissue%20label%3Aenhancement%20in%3Abody%20%22%E6%80%A7%E8%83%BD%E6%94%B9%E5%96%84%22%20sort%3Acreated-asc) の内訳は、優先度が高いもの8件、中程度のもの14件、効果の計測を先に行うもの8件。

一覧の「番号」は文書内の通し番号。「GitHub」は各 Issue へのリンクで、件名からは調査時点の記録に移動できる。起票時に追記した関連 Issue や最新のコードへのリンクは GitHub の本文に記載した。

**まず検証したいのは、pnpm の再探索、共有 Cargo.lock の解析、pnpm list の重複起動の3件。** いずれも結果を変えずに省ける処理を、外部の応答速度に左右されずに数えられる。Cargo の差し戻しに時間がかかる環境では 05・07・08 も優先したい。

- **優先度 高** は、通常のワークスペース処理で繰り返す I/O、大きな入力で急増する処理、監査の時間切れにつながる待ちを中心に選んだ。
- **優先度 中** は、特定の設定や依存の重複、長い版履歴、個別の実行モードで費用が増えるもの。
- **要計測** は、入力や実装方法によってメモリ・通信と処理時間の兼ね合いが変わるもの。

表中の件数はコード上の経路と各項目の入力条件に基づく。07・08 はリポジトリの lock を使った計算と手順の再現を含む。計測済みの実行時間と、条件を置いた試算の区別は末尾の[検証記録](#measurements)に記載した。個別の削減見込みは重なるため合算しない。

## 一覧

| 番号 | GitHub | 優先度 | 件名 | 費用が増える条件・根拠 |
|---:|---:|---|---|---|
| 01 | [#382](https://github.com/owayo/depup/issues/382) | 高 | [pnpm の所属判定でメンバーごとにワークスペース全体を再探索しない](#issue-01) | 100メンバーの2経路で親を200回再検出 |
| 02 | [#383](https://github.com/owayo/depup/issues/383) | 高 | [Rust ワークスペースの Cargo.lock を Git 補完と OSV の判定で共有する](#issue-02) | 100マニフェストでTOMLを300回解析 |
| 03 | [#384](https://github.com/owayo/depup/issues/384) | 高 | [pnpm の age 監査と OSV 監査で同じ段階の pnpm list を共有する](#issue-03) | install 直前の同じグラフを2回取得 |
| 04 | [#385](https://github.com/owayo/depup/issues/385) | 高 | [pnpm の install 前後で同じ npm パッケージの公開日を繰り返し取得しない](#issue-04) | 前後共通の500パッケージ中、直接依存が50件なら計1,050回の照会 |
| 05 | [#386](https://github.com/owayo/depup/issues/386) | 高 | [Cargo.lock の差し戻しに使う公開日を上限付きで先読みする](#issue-05) | 最終監査は最大8件並行、差し戻し前は逐次取得 |
| 06 | [#387](https://github.com/owayo/depup/issues/387) | 高 | [複数の依存の更新をファイル単位でまとめ、全文の再解析とコピーを減らす](#issue-06) | 更新数に比例して全文を再構築 |
| 07 | [#388](https://github.com/owayo/depup/issues/388) | 高 | [Cargo.lock が同じ内容なら差分調査を省き、依存参照はパッケージ名で絞る](#issue-07) | リポジトリの lock で182,712回の候補照合 |
| 08 | [#389](https://github.com/owayo/depup/issues/389) | 高 | [Cargo の差し戻し順を決める際に残りの全ペアを毎回調べない](#issue-08) | 400件の鎖で約1,075万回の包含照合 |
| 09 | [#390](https://github.com/owayo/depup/issues/390) | 中 | [マニフェストごとに重複する age 設定の読み取りと祖先探索をまとめる](#issue-09) | 1マニフェストで基本設定を2回解決 |
| 10 | [#391](https://github.com/owayo/depup/issues/391) | 中 | [--only などで対象が空のときに OSV 用の lock 読み取りと pnpm 起動を省く](#issue-10) | 対象0件でも既存の pnpm lock を照会 |
| 11 | [#392](https://github.com/owayo/depup/issues/392) | 中 | [npm ワークスペースの OSV 基準版を共有 lock ごとに一度だけ解析する](#issue-11) | 50メンバー × 1万エントリを再検証 |
| 12 | [#393](https://github.com/owayo/depup/issues/393) | 中 | [Go と Swift の公開日候補を更新幅で一度に振り分ける](#issue-12) | 1万版で50,005,000回のポインタ比較 |
| 13 | [#394](https://github.com/owayo/depup/issues/394) | 中 | [版一覧キャッシュのヒット時に全バージョンを複製しない](#issue-13) | 同じ2,000版を100宣言で20万要素コピー |
| 14 | [#395](https://github.com/owayo/depup/issues/395) | 中 | [Maven と Swift で版一覧に紐づく取得元を共有し、公開日確認の再取得を省く](#issue-14) | 別の版の日付を求めると一覧を再取得 |
| 15 | [#396](https://github.com/owayo/depup/issues/396) | 中 | [Cargo の版一覧と公開版の依存情報で sparse index の応答を共有する](#issue-15) | 完全一致の依存で同一 URL に2回 GET |
| 16 | [#397](https://github.com/owayo/depup/issues/397) | 中 | [OSV の先読みで選んだ候補を初回判定でも使い、全版の再走査を減らす](#issue-16) | 先読みと本判定で同じ候補を再選択 |
| 17 | [#398](https://github.com/owayo/depup/issues/398) | 中 | [同じ依存の OSV フォールバック照会をマニフェスト間でまとめる](#issue-17) | 同じ版の組を別々に一括照会 |
| 18 | [#399](https://github.com/owayo/depup/issues/399) | 中 | [install 後の OSV 比較で変更したパッケージごとに前後の lock 全体を走査しない](#issue-18) | 前後各1万件、変更1,000パッケージで2,000万回比較 |
| 19 | [#400](https://github.com/owayo/depup/issues/400) | 中 | [GitHub Actions の参照をファイル横断で照会し、Docker Hub の直列待ちを減らす](#issue-19) | ファイル間とイメージ間で直列待ち |
| 20 | [#401](https://github.com/owayo/depup/issues/401) | 中 | [NuGet の DepupSha256 更新で同じ nupkg を一度だけ取得する](#issue-20) | 20プロジェクトで8 MiB の本体を計160 MiB受信する例 |
| 21 | [#402](https://github.com/owayo/depup/issues/402) | 中 | [独立したマニフェストの事前照会を上限付きで並行に進める](#issue-21) | 事前処理が終わるまで依存確認が始まらない |
| 22 | [#403](https://github.com/owayo/depup/issues/403) | 中 | [--audit-lock の OSV 照会で先頭の遅い応答が後続の開始を妨げないようにする](#issue-22) | 先頭の遅延で101件目の開始が遅れる |
| 23 | [#404](https://github.com/owayo/depup/issues/404) | 要計測 | [OSV の修正版表示で勧告の詳細キャッシュ全体を毎回走査しない](#issue-23) | 所見数とキャッシュ件数の積に比例 |
| 24 | [#405](https://github.com/owayo/depup/issues/405) | 要計測 | [Cargo の要求解決で探索中の制約を差分更新し、同じ充足判定を繰り返さない](#issue-24) | 探索の各段階で制約を再構築 |
| 25 | [#406](https://github.com/owayo/depup/issues/406) | 要計測 | [Cargo の Git 依存で取得済みの refs と整列済みタグ一覧を共有する](#issue-25) | キャッシュ済みの全 refs を判定ごとにコピー |
| 26 | [#407](https://github.com/owayo/depup/issues/407) | 要計測 | [Go Proxy で +incompatible のない版一覧を判定のために整列しない](#issue-26) | 該当タグがなくても全件ソート |
| 27 | [#408](https://github.com/owayo/depup/issues/408) | 要計測 | [大量の依存を JSON 出力するときの中間コピーと全文バッファを減らす](#issue-27) | 表示用オブジェクトと出力全文を同時保持 |
| 28 | [#409](https://github.com/owayo/depup/issues/409) | 要計測 | [サブモジュールの読み取り専用の事前確認を並行に進める](#issue-28) | 複数のリモートへの照会を直列実行 |
| 29 | [#410](https://github.com/owayo/depup/issues/410) | 要計測 | [レジストリの版一覧を整列するときに比較のたびに版文字列を解析しない](#issue-29) | 比較1回で2つの版を再解析 |
| 30 | [#411](https://github.com/owayo/depup/issues/411) | 要計測 | [mise の age 例外を併合する際の版の重複判定を高速化する](#issue-30) | 1,000版の重複で500,500回の比較 |

<a id="issue-01"></a>

## 01　pnpm の所属判定でメンバーごとにワークスペース全体を再探索しない

### 現状と影響

子に独自の lock がない場合、`node_resolution_directory` は親の `pnpm-workspace.yaml` を見つけるたびに `detect_manifests` で全言語を検出し直す。OSV の基準版取得と overrides の解決が別々に呼ぶ。さらに `packages.contains` と `push_unique_manifest` は追加のたびに既出パスを先頭から照合する。

### 改善案

実行の読み取り段階で、ルートごとに正規化したメンバーの集合と表示順を保持する。所属の確認と install のグループ分けで共用し、再検証が必要な変更の後には作り直す。子の独自 lock、除外 glob、`.git`・`.depup` の境界とプロジェクト外のリンクの判定を維持する。

### 検証と完了条件

`packages/*` の下に重複なしで100メンバーを置き、各メンバーに対象依存を1件ずつ指定する。既定の OSV と正常な設定では、上記2経路だけで親の再検出は200回。`packages.contains` だけで 200 × 4,950 = 990,000 回のパス比較になる。10・100・500メンバーで `read_dir`、`canonicalize`、パス比較を数え、同じ段階で同じルートを展開する回数がメンバー数に比例しないこと、出力順と対象が一致することを確認する。

### 該当箇所

- [src/node_scope.rs:92-126](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_scope.rs#L92-L126)
- [src/manifest/detector.rs:158-169](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/detector.rs#L158-L169)
- [src/manifest/detector.rs:334-353](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/detector.rs#L334-L353)
- [src/node_lock/osv_baseline.rs:73-82](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock/osv_baseline.rs#L73-L82)
- [src/orchestrator.rs:1277-1314](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1277-L1314)
- [src/install.rs:526-548](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/install.rs#L526-L548)

<a id="issue-02"></a>

## 02　Rust ワークスペースの Cargo.lock を Git 補完と OSV の判定で共有する

### 現状と影響

Git 依存がない `Cargo.toml` でも `enrich_with_cargo_lock` が lock を読み、TOML を解析する。既定の OSV 比較では同じファイルを再読し、`read_audit_lock` の検証と `parse_registry_entries` でさらに2回解析する。正常な共有 lock を参照するマニフェストが100件なら、この2経路で200回読み、300回解析する。`--only` で対象が空でも準備が先に走る。

### 改善案

Git 依存がなければ補完を省く。検証済みの同じ文書から Git・レジストリ・依存グラフの情報を必要な分だけ生成し、書き込み前の同一内容に限り共有する。`--audit-lock` でも [検査済みの内容を再解析してグラフを作る箇所](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/lock_audit.rs#L66-L78) に流用できる。install・差し戻し・外部変更をまたいで古い版を使わない。

### 検証と完了条件

Git 依存なし／あり、OSV 有効／無効、同じ crate の複数版、別の lock、途中の lock 変更、破損した lock を含める。1・10・100マニフェストで TOML 解析回数を数える。共有 lock が不変なら1回、Git 補完も OSV 比較も不要なら0回を目標とし、曖昧な基準版、私設レジストリ、ブランチとタグの区別を保つ。

### 該当箇所

- [src/orchestrator.rs:1045-1047](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1045-L1047)
- [src/orchestrator.rs:2858-2874](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L2858-L2874)
- [src/orchestrator/osv_policy.rs:86-107](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/osv_policy.rs#L86-L107)
- [src/cargo_rollback/audit.rs:19-48](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/cargo_rollback/audit.rs#L19-L48)
- [src/manifest/cargo_lock.rs:107-110](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/cargo_lock.rs#L107-L110)
- [src/manifest/cargo_lock.rs:145-148](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/cargo_lock.rs#L145-L148)

<a id="issue-03"></a>

## 03　pnpm の age 監査と OSV 監査で同じ段階の pnpm list を共有する

### 現状と影響

通常の `--install` では age と OSV の基準を順に作る。両方有効で既存 lock があり、pnpm 固定版の事前保存がない場合、`read_baseline` と `pnpm_osv_baseline` が同じディレクトリで `pnpm list --depth Infinity --lockfile-only --json` を別々に実行する。ワークスペースなら全メンバーの JSON を2回処理する。最終 lock の検証にも同様の重複がある。

### 改善案

まず install 直前の同じ lock・同じ実行ファイルで取得したグラフを共用する。age は元のパッケージ集合、OSV は取得元の確認後の集合を使い分ける。最終監査では lock とマニフェスト、設定、pnpm 実体の同一性を保証できる場合だけ再利用する。

### 検証と完了条件

偽 pnpm で `list` の呼び出しを段階別に数え、同じ install 直前の2回を1回にする。再帰出力のバイト数、時間、最大メモリを比較する。固定版の同期、mise 経由の切り替え、警告、欠落 importer、私設 registry、途中変更、OSV 無効時も確認する。

### 該当箇所

- [src/install/ordinary.rs:211-236](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/install/ordinary.rs#L211-L236)
- [src/install/ordinary.rs:345-389](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/install/ordinary.rs#L345-L389)
- [src/node_lock.rs:298-316](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock.rs#L298-L316)
- [src/node_lock/osv_baseline.rs:32-46](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock/osv_baseline.rs#L32-L46)
- [src/node_lock.rs:525-550](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock.rs#L525-L550)
- [src/install/ordinary/security.rs:69-77](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/install/ordinary/security.rs#L69-L77)
- [src/install/ordinary.rs:647-655](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/install/ordinary.rs#L647-L655)
- [src/node_lock/osv_baseline.rs:5-17](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock/osv_baseline.rs#L5-L17)

<a id="issue-04"></a>

## 04　pnpm の install 前後で同じ npm パッケージの公開日を繰り返し取得しない

### 現状と影響

既存 pnpm lock の事前検査と install 後の age 監査はそれぞれ `HttpClient` と `NpmAdapter` を作り、lock 内の公開パッケージ名ごとにメタデータを取得する。通常の直接依存チェックでも同じ URL を読む。前後とも同じ500パッケージを監査し、うち50パッケージを直接依存として照会するなら、再試行なしで 500 + 500 + 50 = 1,050 回の GET が発生し得る。

### 改善案

実行内で接続と取得済みの公開日時を共有する。候補から外れた deprecated 版も含む `time` を保持し、監査では実際に解決した版の日時を参照する。新しい版の欠落や不完全な応答では再取得する。取得元と所有者の確認は各段階で行い、例外を適用した判定結果は共有しない。

### 検証と完了条件

偽レジストリで前後の版が同じ場合、版だけ変わる場合、最初の応答に新しい版がない場合を比較する。リクエスト数・転送量・経過時間を採る。不変かつ完全な応答では公開パッケージごとに1回を目標とする。リダイレクト、私設 scope、公開日不明、監査中の lock 変更、180秒の期限で従来の停止・復元結果が変わらないこと。

### 該当箇所

- [src/orchestrator/node_preflight.rs:301-333](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/node_preflight.rs#L301-L333)
- [src/node_lock.rs:215-259](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock.rs#L215-L259)
- [src/node_lock.rs:1030-1053](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock.rs#L1030-L1053)
- [src/registry/npm.rs:140-182](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/npm.rs#L140-L182)
- [src/registry/npm.rs:261-268](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/npm.rs#L261-L268)
- [src/install/ordinary.rs:126-142](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/install/ordinary.rs#L126-L142)
- [src/install/ordinary.rs:647-655](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/install/ordinary.rs#L647-L655)

<a id="issue-05"></a>

## 05　Cargo.lock の差し戻しに使う公開日を上限付きで先読みする

### 現状と影響

`run_pass` は依存元順に1件ずつ `versions.fetch` を待つ。キャッシュにない推移依存が多いと、独立した sparse index の通信が直列に並び、差し戻しと同じ時間予算を消費する。最終監査の `finalize` は既に8件並行で動く。

### 改善案

先行する数件分の読み取りだけを既存の同時実行枠で重ねる。結果の適用、`cargo update`、再試行、進捗は `dependents_first` の順を保つ。対象の変更と残り時間を確認し、不要になった要求は打ち切る。API の毎秒1件制限、yank 済みの版と最終監査の独立した予算を保つ。

### 検証と完了条件

未取得の異なる64 crate を用意し、偽 adapter で各応答を50 ms 遅らせる。通信だけの理想値は直列3.2秒、8件ずつ同時に取得すれば0.4秒。実測では最大同時数・時間切れ時の未確認数・差し戻し順を記録する。同名複数版、API への切り替え、途中で lock が変わる場合も検証する。

### 該当箇所

- [src/cargo_rollback/audit.rs:832-888](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/cargo_rollback/audit.rs#L832-L888)
- [src/cargo_rollback/audit.rs:1011-1033](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/cargo_rollback/audit.rs#L1011-L1033)
- [src/cargo_rollback/audit.rs:1446-1469](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/cargo_rollback/audit.rs#L1446-L1469)
- [src/registry/versions.rs:106-125](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/versions.rs#L106-L125)
- [src/registry/crates_io.rs:29-43](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/crates_io.rs#L29-L43)

<a id="issue-06"></a>

## 06　複数の依存の更新をファイル単位でまとめ、全文の再解析とコピーを減らす

### 現状と影響

`ManifestWriter` は同じファイルの更新を順に `update_version` / `update_git_tag` に渡す。毎回直前の全文を受け取り、新しい `String` を返す。Node と Composer は JSON の対象範囲、Cargo は宣言位置、Python は TOML、NuGet は XML、Gradle は変数とコメントを毎回解析する。`--dry-run` でもこの処理を通る。既存ベンチは末尾1件の書き換えを測るため、更新件数を増やしたときの費用が見えない。

### 改善案

まず独立した値の範囲を特定できる形式で、元の文書から編集箇所をまとめて収集し、出力を一度組み立てる。共有変数、衝突、タグ、連動する checksum などは形式別に扱い、対応前の形式には従来の経路を残す。

### 検証と完了条件

依存1,000件に対して1・100・1,000件を更新し、`apply_updates` 全体の時間、確保量、全文解析回数を測る。最初は JSON と `pyproject.toml` を対象にする。出力バイト列、BOM、CRLF、コメント、重複宣言、失敗した依存の位置、部分成功、dry-run と実書き込みの結果を照合する。

### 該当箇所

- [src/manifest/writer.rs:300-389](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/writer.rs#L300-L389)
- [src/manifest/writer.rs:431-456](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/writer.rs#L431-L456)
- [src/manifest/pyproject_toml.rs:421-470](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/pyproject_toml.rs#L421-L470)
- [src/manifest/gradle.rs:1136-1193](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/gradle.rs#L1136-L1193)
- [src/manifest/nuget.rs:239-262](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/nuget.rs#L239-L262)
- [src/manifest/package_json.rs:62-86](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/package_json.rs#L62-L86)
- [src/manifest/composer_json.rs:48-75](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/composer_json.rs#L48-L75)
- [src/manifest/cargo_toml.rs:399-435](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/cargo_toml.rs#L399-L435)
- [examples/manifest_update_bench.rs:194-219](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/examples/manifest_update_bench.rs#L194-L219)

<a id="issue-07"></a>

## 07　Cargo.lock が同じ内容なら差分調査を省き、依存参照はパッケージ名で絞る

### 現状と影響

`observe` は直前の文字列と一致しても前後両方の `lock_tables` を構築する。各テーブルでは `resolve_edge` が依存参照ごとに全 ID を調べ、一意性を確かめるために2件目の一致を探す。`c5a3605` の `Cargo.lock` は276パッケージ、662参照、全参照が一意。1回の構築で 276 × 662 = 182,712 回、同一内容の前後比較だけで365,424回 ID を調べる計算になる。

### 改善案

内容が完全に一致したら既存の外部変更フラグを維持して早期に戻る。内容が違う場合は `name` ごとに候補 ID のリストを作り、同名の中で版と source を確認する。重複 ID を集合で潰さず、曖昧な参照は解決しない。

### 検証と完了条件

`c5a3605` の lock の各参照について同名 ID 数を合計すると706件。これは候補数の比較で、索引構築時間は別途測る。1,000・5,000パッケージで同一内容と1件変更の両方を測定する。Git の `#commit`、source 違い、参照の重複・欠損、外部編集後の復元可否が一致すること。

### 該当箇所

- [src/cargo_rollback/audit/restore.rs:48-63](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/cargo_rollback/audit/restore.rs#L48-L63)
- [src/cargo_rollback/audit/restore.rs:106-121](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/cargo_rollback/audit/restore.rs#L106-L121)
- [src/cargo_rollback/lock_entries.rs:82-136](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/cargo_rollback/lock_entries.rs#L82-L136)
- [src/cargo_rollback/batch.rs:131-140](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/cargo_rollback/batch.rs#L131-L140)

<a id="issue-08"></a>

## 08　Cargo の差し戻し順を決める際に残りの全ペアを毎回調べない

### 現状と影響

`dependents_first` は対象から到達できる対象集合を作り、次の1件を選ぶたびに `remaining` の二重探索で依存元の有無を調べる。`p0399 → … → p0000` のように依存元の名前が辞書順で後ろに来る鎖 では `below[other].contains(key)` が100件で171,600回、200件で1,353,200回、400件で10,746,400回になる。

### 改善案

まず既存の到達集合から各対象の依存元数を計算し、0件の候補を順序付き集合に入れる。1件出力したらその依存先の残数だけを更新する。候補が空なら現在と同じく残りの辞書順先頭を選ぶ。到達集合自体のメモリは別途測り、対象外の中間ノードを経由する順序を守る。

### 検証と完了条件

`c5a3605` の lock で crates.io の275件をすべて対象としたモデルでは、現行の包含照合491,853回に対し、残数の減算は2,631回。4頂点で自己辺を除く全4,096グラフ × 空でない15対象集合の計61,440通りで、両手順の出力順は一致した。Rust の同値テストでも鎖・ダイヤモンド・循環・独立成分を確認し、時間と確保量を測る。

### 該当箇所

- [src/cargo_rollback/graph.rs:96-141](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/cargo_rollback/graph.rs#L96-L141)
- [src/cargo_rollback/audit.rs:832-844](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/cargo_rollback/audit.rs#L832-L844)

<a id="issue-09"></a>

## 09　マニフェストごとに重複する age 設定の読み取りと祖先探索をまとめる

### 現状と影響

`manifest_filter_with_source` は `filter_with_source` と `resolved_age_policy_for_language` の両方から `age::resolve` を呼ぶ。後者はさらに `project_scope_root` を求め直し、`validate_scope` で同じ祖先の設定を読み直す。通常の1マニフェストで `age::resolve` が2回、`project_scope_root` がこの経路だけで3回走る。

### 改善案

検証済みの設定値、出典、通知に必要な情報を一度に取得し、そこに言語別の設定を合成する。変化のない読み取り段階でルートと祖先ごとの設定を共有する。更新後に再検証が必要な設定や、言語・環境・プロジェクトで異なる例外は区別する。

### 検証と完了条件

同じ親の下に100メンバーを置き、メンバー分の基本ポリシー解決200回とルート探索300回を基準に、設定の読み取りと TOML 解析を数える。`--no-age`、子の厳しい設定、壊れた設定、例外の無効化、同じ通知を1回だけ出す挙動と JSON の出典を比較する。

### 該当箇所

- [src/orchestrator.rs:1518-1550](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1518-L1550)
- [src/orchestrator.rs:1572-1625](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1572-L1625)
- [src/orchestrator/age.rs:25-49](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/age.rs#L25-L49)
- [src/orchestrator/age.rs:130-201](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/age.rs#L130-L201)

<a id="issue-10"></a>

## 10　--only などで対象が空のときに OSV 用の lock 読み取りと pnpm 起動を省く

### 現状と影響

`prepare_manifest_check` は `--only`・`--exclude` や取得元による除外を判定する前に `osv_baselines` を呼ぶ。既定の OSV 比較が有効なとき、選択される依存がなくても lock を探し、既存の pnpm lock があれば `refresh_snapshot` から外部コマンドを起動し得る。大きなモノレポから1件だけ選ぶ操作にも影響する。

### 改善案

設定の妥当性は従来どおり確かめ、OSV 比較に使う可能性がある依存が残った段階で基準版を解決する。明示的な除外、空マニフェスト、対象外の取得元で不要な読み取りを省く。install の共有 lock 監査と、後で再選択する候補に必要な基準は維持する。

### 検証と完了条件

既存 pnpm lock と `--only` に一致しない依存だけを用意し、偽 pnpm で直接依存の OSV 基準取得に伴う `list` が0回になることを確認する。別メンバーに対象が1件ある場合、壊れた age 設定、すべて除外、部分選択で対象数・スキップ理由・エラーと終了コードを比較する。

### 該当箇所

- [src/orchestrator.rs:1263-1309](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1263-L1309)
- [src/orchestrator.rs:1339-1358](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1339-L1358)
- [src/orchestrator/osv_policy.rs:86-128](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/osv_policy.rs#L86-L128)
- [src/node_lock/osv_baseline.rs:73-93](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock/osv_baseline.rs#L73-L93)

<a id="issue-11"></a>

## 11　npm ワークスペースの OSV 基準版を共有 lock ごとに一度だけ解析する

### 現状と影響

pnpm には解決ディレクトリ単位のキャッシュがある。npm は各 `package.json` から同じ `package-lock.json` または `npm-shrinkwrap.json` を前後2回読み、毎回 JSON の解析、全体の収集、必須依存の検査を行う。`.depup` で同一 npm workspace の50メンバーを指定し、`packages` が1万行なら、検証ループだけで50万行を見る。

### 改善案

ルートと実際の lock パスごとに、読み取り時の内容と検証済みの `packages` を共有する。各メンバーではその importer からの解決だけを行う。読み取りの前後で内容が変わった場合やルートの宣言が変わった場合は結果を破棄する。

### 検証と完了条件

共通の `workspaces` と1・10・50の `.depup` エントリを使い、同一 lock の全体解析・全体検証が読み取り段階に各1回で済むことを確認する。ネストした `node_modules`、alias、リンク、異なる版、shrinkwrap 優先、壊れた lock と途中変更で基準版を取り違えないこと。

### 該当箇所

- [src/node_lock/osv_baseline.rs:73-117](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock/osv_baseline.rs#L73-L117)
- [src/node_lock/osv_baseline.rs:118-155](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock/osv_baseline.rs#L118-L155)
- [src/node_lock.rs:692-719](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock.rs#L692-L719)
- [src/node_scope.rs:111-119](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_scope.rs#L111-L119)
- [src/orchestrator/osv_policy.rs:125-136](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/osv_policy.rs#L125-L136)

<a id="issue-12"></a>

## 12　Go と Swift の公開日候補を更新幅で一度に振り分ける

### 現状と影響

`release_date_candidates` は許容範囲内の `within` を作り、全候補について `within.iter().any` でポインタを探し直す。制限なしでは全件が含まれるため、新しい版が1,000件で500,500回、10,000件で50,005,000回比較する。最初の1件で公開日が確定してもこの処理は走る。さらに名前をコピーしてから、確認のたびに元の配列を線形探索する。

### 改善案

更新幅の判定を共通の述語にし、版の添字を `within` と `beyond` に一度で振り分ける。制限なしなら全件を前者に渡す。既存のソート条件と確認順を維持し、公開日を同じ要素へ直接反映する。重複や同順の版の扱いを確認する。

### 検証と完了条件

Go の1,000・10,000版で、制限なし／patch／minor と、最初の候補が通る場合／若い版が続く場合を比較する。振り分けの比較回数、確保量、HTTP 要求の順序と回数を記録する。Swift の照会上限、Go の現在版、上限外の理由表示、OSV 再選択も検証する。

### 該当箇所

- [src/update/mod.rs:706-728](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/update/mod.rs#L706-L728)
- [src/update/mod.rs:972-989](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/update/mod.rs#L972-L989)
- [src/orchestrator.rs:1875-1912](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1875-L1912)
- [src/orchestrator.rs:1935-1950](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1935-L1950)

<a id="issue-13"></a>

## 13　版一覧キャッシュのヒット時に全バージョンを複製しない

### 現状と影響

`VersionFetcher::fetch` は登録時とヒット時に `Vec<VersionInfo>` を共有 Mutex の内側で clone する。各版は少なくとも版文字列を所有する。同じ2,000版を持つパッケージを100マニフェストが要求すると、1回の登録と99回のヒットで合計20万要素分のコピーが発生する。OSV の後半を待つ間も一覧が残る。

### 改善案

不変の一覧を `Arc<[VersionInfo]>` などで共有し、ロック中は参照だけを複製する。日付の補完や OSV での除外は宣言ごとに添字や差分で扱う。公開型 `VersionCache` の互換性を確認し、mise の例外、取得元の区別、再取得と失敗の共有を維持する。

### 検証と完了条件

偽 adapter で2,000版を返し、同じ依存を1・10・100マニフェストに配置する。通信1回のまま確保回数、累計確保量、ピークメモリを比較する。異なる age や OSV の結果が他の宣言へ漏れず、別キーの取得が並行することを確認する。

### 該当箇所

- [src/registry/versions.rs:65-125](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/versions.rs#L65-L125)
- [src/registry/versions.rs:230-238](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/versions.rs#L230-L238)
- [src/update/version_info.rs:16-28](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/update/version_info.rs#L16-L28)
- [src/orchestrator.rs:93-134](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L93-L134)
- [src/orchestrator.rs:2429-2435](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L2429-L2435)

<a id="issue-14"></a>

## 14　Maven と Swift で版一覧に紐づく取得元を共有し、公開日確認の再取得を省く

### 現状と影響

版一覧は実行内で共有されるが、Maven の版ごとのリポジトリと Swift のタグ名はアダプタごとに保存される。別のマニフェストが一覧キャッシュに当たり、最初とは異なる版の未取得の公開日を求めると、そのアダプタでは対応表が空なので `fetch_versions` を再実行する。Swift ではタグ全ページ、Maven では設定先ごとの metadata が再取得対象になる。

### 改善案

同一の取得元設定を持つアダプタ間で、版一覧とその取得に使った対応表を同じ単位で共有・更新する。Maven はリポジトリの順序とプラグイン用設定を含める。Swift はタグの原綴りと曖昧性も保持する。

### 検証と完了条件

同じ依存に異なる更新幅・上限を持つマニフェストを2つ用意し、別の版の日付を引かせる。偽 HTTP サーバーで一覧の各ページ・各 URL が1回、必要な日付だけが版ごとに1回になることを確認する。リポジトリの優先順を変えた場合は共有しない。曖昧なタグと公開日不明の判定も保つ。

### 該当箇所

- [src/orchestrator.rs:1387-1401](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1387-L1401)
- [src/registry/versions.rs:79-100](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/versions.rs#L79-L100)
- [src/registry/maven_central.rs:317-352](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/maven_central.rs#L317-L352)
- [src/registry/github_tags.rs:708-750](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/github_tags.rs#L708-L750)

<a id="issue-15"></a>

## 15　Cargo の版一覧と公開版の依存情報で sparse index の応答を共有する

### 現状と影響

公開者情報が不要な通常の候補取得は `index_versions` が sparse index を取得する。Rust の更新候補があり、完全一致の要求を含むと `align_cargo_requirements` から `fetch_published_releases` が同じ URL をもう一度読む。各種類のキャッシュは別々なので、両方を使う20 crate では正常時にも40回の GET になり得る。

### 改善案

完全一致の宣言など依存情報が必要になり得る crate に限り、1つの応答から両方を作るか、2回目の解析まで応答を保持する。全 crate の生データを長期間保持しない。候補一覧と依存情報の妥当性を別々に判定し、公開者を要する場合と index の欠落時は API の経路を維持する。

### 検証と完了条件

偽 sparse index で `=1.0.0` の20件に更新先を用意し、`--include-pinned` で GET 数、転送量、最大メモリを比較する。通常の caret 指定だけの場合も測る。yank 済み、公開日欠落、依存情報の欠落、install 後の新しい版の再取得と、要求を満たす組の選択が変わらないこと。

### 該当箇所

- [src/registry/crates_io.rs:435-475](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/crates_io.rs#L435-L475)
- [src/registry/crates_io.rs:547-564](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/crates_io.rs#L547-L564)
- [src/orchestrator/cargo_requirements.rs:148-170](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/cargo_requirements.rs#L148-L170)
- [src/registry/versions.rs:195-227](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/versions.rs#L195-L227)

<a id="issue-16"></a>

## 16　OSV の先読みで選んだ候補を初回判定でも使い、全版の再走査を減らす

### 現状と影響

通常の OSV 対象依存は、先読みの `prefetch_osv` と後半の `judge_with_osv` が同じ候補一覧で `judge` を呼ぶ。Maven では公開日を確かめるための `resolve_java_release_dates` も前後で走り、既知の日時で即時に戻る場合でも候補選択を繰り返す。各選択は現在版の探索、安定版や範囲の絞り込み、age 判定のために一覧を走査する。

### 改善案

必要な日付がそろった段階の最初の判定結果を後半へ渡す。先読みで lock の基準版を照会する場合も、更新候補と照会対象は別に保持する。候補を除外した後や判定に使う証拠が変わった場合は再判定する。

### 検証と完了条件

偽レジストリに1・100・2,000版を置く。OSV で最初の候補が通る Node 依存の `judge` が2回から1回になることを測る。既に最新の場合、Maven の若い版、Go の日付再取得、基準版の先行照会、フォールバックで判定と HTTP 順序が一致すること。

### 該当箇所

- [src/orchestrator.rs:642-667](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L642-L667)
- [src/orchestrator.rs:676-703](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L676-L703)
- [src/orchestrator.rs:1172-1179](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1172-L1179)
- [src/orchestrator.rs:2001-2069](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L2001-L2069)
- [src/orchestrator.rs:2629-2651](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L2629-L2651)
- [src/update/mod.rs:517-562](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/update/mod.rs#L517-L562)

<a id="issue-17"></a>

## 17　同じ依存の OSV フォールバック照会をマニフェスト間でまとめる

### 現状と影響

先頭候補が外れると依存ごとに全版を1件ずつ判定し直し、全候補を並べてから100件に切る。`prepared` はこの判定ループの中だけで有効。`prepare_fallbacks` は通常の版別キャッシュや処理中の要求を調べずに `querybatch` を送る。さらに通常経路と違って `lookup_key` を通さず、名前を正規化する対象で再利用しにくい。

### 改善案

同じ正規化キーを使用し、完了済み・処理中の照会を共有する。候補順は宣言ごとに保ち、重複を除いた未照会の版だけをまとめる。全件ソートの費用も測り、必要なら次の100件を順序どおりに取り出す。

### 検証と完了条件

同じ依存を10メンバーで使い、先頭を除外した後の候補を同じ20版にする。単純なケースで同じ20件のバッチを10回から1回に減らせることを偽 HTTP サーバーで確認する。大小文字を含む Packagist、Gradle Wrapper、続きのページ、更新日時の違う勧告、バッチ拒否・再試行も確認する。

### 該当箇所

- [src/orchestrator.rs:2697-2711](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L2697-L2711)
- [src/osv.rs:25-39](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/osv.rs#L25-L39)
- [src/osv.rs:462-486](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/osv.rs#L462-L486)
- [src/osv.rs:645-668](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/osv.rs#L645-L668)
- [src/osv.rs:709-721](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/osv.rs#L709-L721)

<a id="issue-18"></a>

## 18　install 後の OSV 比較で変更したパッケージごとに前後の lock 全体を走査しない

### 現状と影響

`check_changes` は新しく入った版から名前を集め、その名前ごとに `before` と `after` の両集合を先頭から絞り込む。前後各10,000エントリ、変更したパッケージが1,000種類で全件成功なら、版の取り出しだけで2,000万回の名前比較になる。処理は180秒の検査予算に含まれる。

### 改善案

`BTreeSet<(名前, 版)>` が整列済みであることを使い、各パッケージ名の開始位置から連続範囲だけ読むか、前後を1回ずつ名前でグループ化する。変更したパッケージが少ないケースと多いケースを比較して決める。

### 検証と完了条件

前後各1万件で変更したパッケージが1・100・1,000件の入力を使い、即時応答の偽 `check` で照合時間と確保量を測る。同じ名前の残った版・消えた版・追加版がコールバックへ従来と同じ順で渡り、削除だけの名前は対象にならないこと。最大8件の同時実行、失敗時の停止、通知順を保つ。

### 該当箇所

- [src/install/security.rs:10-69](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/install/security.rs#L10-L69)
- [src/install/ordinary/security.rs:24-94](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/install/ordinary/security.rs#L24-L94)

<a id="issue-19"></a>

## 19　GitHub Actions の参照をファイル横断で照会し、Docker Hub の直列待ちを減らす

### 現状と影響

`uses` の `.buffered(4)` が効くのは単一ファイル内だけで、外側は `update_file` が完了するまで次のファイルに進まない。Docker イメージは `uses` がすべて完了してから1件ずつ `await` する。各ファイルに別のアクションが1つずつある場合、複数ファイルでも実質1並行になる。

### 改善案

列挙が成功してから、少数ファイル分の読み取り専用の解決を共通の上限付きキューへ入れる。GitHub と Docker Hub はそれぞれ上限を設け、同じリポジトリや同じイメージタグへの照会を共有する。編集は入力順に戻して元ファイルとの一致を再検査する。

### 検証と完了条件

1ファイルに12参照、12ファイルに1参照ずつ、1ジョブに異なる8イメージの3ケースを遅延付きの偽応答で比較する。最大同時数、重複要求、経過時間を記録する。列挙失敗時の全件停止、age・SHA と版コメント・digest、表示順、ネストした参照の検査、GitHub の認証情報を Docker Hub に渡さないことを維持する。

### 該当箇所

- [src/orchestrator/github_actions.rs:216-240](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/github_actions.rs#L216-L240)
- [src/orchestrator/github_actions.rs:346-400](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/github_actions.rs#L346-L400)
- [src/orchestrator/github_actions.rs:478-502](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/github_actions.rs#L478-L502)
- [src/registry/docker_hub.rs:109-135](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/docker_hub.rs#L109-L135)

<a id="issue-20"></a>

## 20　NuGet の DepupSha256 更新で同じ nupkg を一度だけ取得する

### 現状と影響

`NuGetParser::prepare` は各プロジェクトの更新ごとに `checksums` を待つ。正規化後の ID・版が同じでもファイル間で共有されず、アーカイブ全体を毎回メモリへ読み込む。20プロジェクトが同じ8 MiB のパッケージを更新する例では、受信する本体の合計は160 MiB になる。dry-run も同じ経路を通る。

### 改善案

正規化した ID と版で要求をまとめ、必要なメンバーのハッシュを一度求めて各宣言に配る。展開サイズの予算とエラーは元の要求ごとに判定する。異なるパッケージを並行に処理する場合は、同時に保持するアーカイブの合計サイズも制限する。

### 検証と完了条件

同一パッケージで同じファイルと異なるファイルを要求し、ダウンロードが1回、各宣言のハッシュが現行と同一であることを確認する。`.`、存在しない項目、壊れた ZIP、64 MiB の上限、ID の大小文字、別版、dry-run と書き込み時の再検査を含める。

### 該当箇所

- [src/manifest/nuget.rs:178-225](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/manifest/nuget.rs#L178-L225)
- [src/registry/nuget.rs:133-155](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/nuget.rs#L133-L155)
- [src/registry/nuget.rs:167-200](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/nuget.rs#L167-L200)
- [src/orchestrator.rs:1463-1474](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1463-L1474)

<a id="issue-21"></a>

## 21　独立したマニフェストの事前照会を上限付きで並行に進める

### 現状と影響

本体の依存確認は複数マニフェストにまたがって並行処理するが、その前に `prepare_manifest_check` を1件ずつ待つ。独立した pnpm ルートの子プロセス、PyPI メタデータ、所有者確認がすべて完了するまで最初の依存確認も始まらない。pnpm は共有マップのロックを持ったまま `refresh_snapshot` を待つため、外側だけ並行化してもそこで直列になる。

### 改善案

独立した準備を小さな上限で並行に進める。ルートごとの進行中の処理を共有してマップのロックを I/O 前に解放する。PyPI の同じ要求や所有者の確認も重複させず、全体の通信枠、設定や通知の表示順、Swift の照会上限を維持する。

### 検証と完了条件

別々の8ルートと同じルートの8メンバーを分けて試す。偽 pnpm と偽 HTTP 応答を遅らせ、準備の時間、最初の版照会までの時間、同時数、ルート別起動回数を記録する。同一ルートで1回、独立したルートは並行になり、エラーが該当するマニフェストだけに帰属すること。

### 該当箇所

- [src/orchestrator.rs:1102-1135](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1102-L1135)
- [src/orchestrator.rs:1277-1315](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1277-L1315)
- [src/orchestrator.rs:1360-1385](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1360-L1385)
- [src/node_lock/osv_baseline.rs:82-94](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/node_lock/osv_baseline.rs#L82-L94)
- [src/orchestrator.rs:1655-1686](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L1655-L1686)

<a id="issue-22"></a>

## 22　--audit-lock の OSV 照会で先頭の遅い応答が後続の開始を妨げないようにする

### 現状と影響

`check` は整列した版を `.buffered(100)` で処理する。最初の要求だけに再試行が必要になると、後続99件が終わっても結果を取り出せず、101件目以降が待たされる。HTTP の送信枠が空いても新しい照会を始められない。

### 改善案

入力番号を付け、完了順に結果を処理して、最後に所見とエラーを元の順に戻す。処理中の照会は100件、OSV の同時送信は16件を上限とする。成功件数だけで済む空の応答は早めに解放する。

### 検証と完了条件

300件の照会で最初の応答だけを明示的に保留し、101件目が開始できることをイベントで検証する。通常時と再試行時のバッチ数・サイズ・総時間を比較し、要求が細切れにならないかも確認する。全件数、修正版、`via`、エラー順、終了コードを照合する。

### 該当箇所

- [src/orchestrator/lock_audit.rs:104-142](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/lock_audit.rs#L104-L142)
- [src/osv.rs:46-54](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/osv.rs#L46-L54)
- [src/orchestrator.rs:112-134](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L112-L134)

<a id="issue-23"></a>

## 23　OSV の修正版表示で勧告の詳細キャッシュ全体を毎回走査しない

### 現状と影響

`reported_fixes` は所見ごとに `records` をロックし、全キャッシュを順に見て `advisories.iter().any` で ID を照合する。さらに範囲の走査と SemVer の解析までロックを保持する。1,000件の詳細が登録済みで、1勧告ずつの所見が500件なら、50万件分の詳細を調べる。

### 改善案

ID と更新日時の対応を維持しつつ、該当 ID から必要なレコードだけを参照できる索引を持つか、取得した時点で修正版候補を抽出する。必要な `Arc` だけを取り出し、範囲判定やソートをロック外で行う。

### 検証と完了条件

偽の詳細データを100・1,000・10,000件入れて、走査数とロック保持時間を測る。複数の更新日時、異なるパッケージを含む勧告、取り下げ、Git 範囲、修正版不明、複数ページで結果を比較する。

### 該当箇所

- [src/orchestrator/lock_audit.rs:114-138](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/lock_audit.rs#L114-L138)
- [src/osv.rs:177-201](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/osv.rs#L177-L201)
- [src/osv.rs:603-640](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/osv.rs#L603-L640)
- [src/osv.rs:729-745](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/osv.rs#L729-L745)

<a id="issue-24"></a>

## 24　Cargo の要求解決で探索中の制約を差分更新し、同じ充足判定を繰り返さない

### 現状と影響

`solve` は `preexisting` を呼び、直後の `conflicts` から同じ計算をもう一度行う。探索中は選択肢ごと、影響する crate ごとに `demands` が割り当て配列全体を走査し、`satisfiable` は全公開版と要求を照合し直す。宣言500件で1万回、各回1 crate に触れる例では割り当ての参照だけで500万件になる。

### 改善案

同じ問題の初期衝突判定を共用する。探索中に crate 別の要求を追加し、戻るときに取り除く。公開版集合が確定した範囲で、版と要求の一致結果も再利用できるか測る。候補を拡張して問題が変わる前後は区別する。

### 検証と完了条件

宣言数・互換系列・衝突箇所を変え、割り当て走査数、`VersionReq::matches` 回数、時間とメモリを比較する。既存衝突の除外、探索順、選択した版、理由文、64要求の境界、探索予算を使い切った際の `Unverified` が同じことを小規模な全探索でも照合する。

### 該当箇所

- [src/orchestrator/cargo_requirements.rs:345-353](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/cargo_requirements.rs#L345-L353)
- [src/orchestrator/cargo_requirements.rs:424-431](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/cargo_requirements.rs#L424-L431)
- [src/orchestrator/cargo_requirements/solver.rs:102-145](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/cargo_requirements/solver.rs#L102-L145)
- [src/orchestrator/cargo_requirements/solver.rs:149-196](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/cargo_requirements/solver.rs#L149-L196)
- [src/orchestrator/cargo_requirements/solver.rs:294-324](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/cargo_requirements/solver.rs#L294-L324)
- [src/orchestrator/cargo_requirements/solver.rs:449-493](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/cargo_requirements/solver.rs#L449-L493)

<a id="issue-25"></a>

## 25　Cargo の Git 依存で取得済みの refs と整列済みタグ一覧を共有する

### 現状と影響

`git ls-remote` の結果は URL ごとに共有されるが、ヒットのたびに heads・tags の `HashMap<String, String>` 全体を複製する。さらに各依存がタグ名の整列と重複排除、安定版の並べ替えを行う。タグの age 確認でも未確認の対象ごとに同じ refs を取り出す。タグ表が1万行で20候補を確認すると、日付判定のための複製だけで20万行に達し得る。

### 改善案

内部用に不変の refs を参照で共有する経路を用意し、タグ名と安定版順を URL ごとに必要時に1回だけ構築する。日付判定へ既に確認したタグとそのオブジェクトの情報を渡す。公開 API と同一 URL の失敗共有は維持する。

### 検証と完了条件

偽リモートに軽量タグ、注釈付きタグと `^{}`、同順位、日付形式、プレリリースを混ぜる。1万行を50宣言から使い、子プロセス数、タグ整列回数、累計確保量を比較する。コミットとタグオブジェクトの区別、age、更新幅、照会上限を保つ。

### 該当箇所

- [src/registry/git_remote.rs:37-72](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/git_remote.rs#L37-L72)
- [src/registry/git_remote.rs:123-165](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/git_remote.rs#L123-L165)
- [src/registry/git_remote/age.rs:126-147](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/git_remote/age.rs#L126-L147)
- [src/orchestrator/git.rs:141-194](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator/git.rs#L141-L194)
- [src/orchestrator.rs:3077-3087](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/orchestrator.rs#L3077-L3087)

<a id="issue-26"></a>

## 26　Go Proxy で +incompatible のない版一覧を判定のために整列しない

### 現状と影響

`last_compatible_before_incompatible` は `+incompatible` が1件もない一覧もコピーして SemVer 順に並べる。除外が必要な場合は `filter_incompatible_versions` が添字をもう一度同じ基準で並べ、最後に `VersionInfo` の返却順にも整列する。

### 改善案

対象タグがなければ最初の並べ替えを省き、存在する場合は同じ安定ソートの結果を境界選択と除外で共用する。最後の返却順は比較関数が異なるため、同値性を確認せずに統合しない。

### 検証と完了条件

100・1,000・10,000版で対象なし／すべて対象／混在を作り、SemVer 比較回数、確保量と時間を測る。`go.mod` が実在・合成・取得失敗の3ケースで、`retract` の情報源、同順位版の順序、公開日確認、HTTP の要求先が変わらないこと。

### 該当箇所

- [src/registry/go_proxy.rs:212-225](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/go_proxy.rs#L212-L225)
- [src/registry/go_proxy.rs:249-276](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/go_proxy.rs#L249-L276)
- [src/registry/go_proxy.rs:484-535](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/go_proxy.rs#L484-L535)
- [src/update/version_info.rs:637-656](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/update/version_info.rs#L637-L656)

<a id="issue-27"></a>

## 27　大量の依存を JSON 出力するときの中間コピーと全文バッファを減らす

### 現状と影響

通常の `--json` は全マニフェストの表示用データを作り、依存名や OSV の補足などを clone する。さらに `to_string_pretty` で JSON 全文を別の文字列として保持してから書き出す。エラーの文字列化も `errors` と `diagnostics` で2回行う。

### 改善案

元データから参照できる値は借用し、同じ診断文は1回生成する。バッファ付きの出力先に直接シリアライズする方法を試す。小さな書き込みが増えないか、途中で出力先が閉じた場合のエラー処理も確認する。

### 検証と完了条件

1万件と10万件の更新・スキップ・失敗を含む結果を用意し、出力を保持しない計数用 writer でピークメモリ、確保量、書き込み回数と所要時間を比較する。通常・verbose・quiet のキー順、空配列、省略フィールド、インデント、末尾改行をバイト単位で照合する。

### 該当箇所

- [src/output/json.rs:239-302](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/output/json.rs#L239-L302)
- [src/output/json.rs:384-468](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/output/json.rs#L384-L468)
- [src/main.rs:216-220](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/main.rs#L216-L220)

<a id="issue-28"></a>

## 28　サブモジュールの読み取り専用の事前確認を並行に進める

### 現状と影響

フィルター確認後にサブモジュールごとに `update_one` を最後まで待つ。親の index、設定、作業ツリー、リモート参照の確認に多数の Git プロセスを起動し、別のサブモジュールへの `ls-remote` も直列になる。dry-run も同じ順序で待つ。

### 改善案

まず dry-run で独立した確認を少数並行にする。実更新では読み取り専用の準備と変更を分け、`fetch` と checkout は従来の順に行う。実行直前に対象パス、親の gitlink、作業ツリー、リモートと fast-forward の条件を再確認する。重複する実体を並行に変更しない。

### 検証と完了条件

ローカルに1・8・32サブモジュールを用意し、偽 Git で応答の遅いリモートを混ぜる。起動数、同時数、総時間、出力順を記録する。タグ・ブランチ、無効な指定の事前拒否、作業中の変更、失敗の分離、dry-run の無変更を `tests/submodules.rs` で検証する。

### 該当箇所

- [src/submodules.rs:77-91](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/submodules.rs#L77-L91)
- [src/submodules.rs:261-315](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/submodules.rs#L261-L315)
- [src/submodules.rs:359-422](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/submodules.rs#L359-L422)
- [src/submodules.rs:609-654](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/submodules.rs#L609-L654)

<a id="issue-29"></a>

## 29　レジストリの版一覧を整列するときに比較のたびに版文字列を解析しない

### 現状と影響

npm、PyPI、crates.io、RubyGems、Packagist、Maven などのアダプタが `versions.sort()` を呼ぶ。`VersionInfo::cmp` は `compare_versions` で両方の文字列を毎回解析する。比較1回あたり2回の分解があり、数値やプレリリースの要素を `Vec` などに組み立てる。順不同の長い履歴で同じ版を何度も解析する。

### 改善案

返却順を必要とする呼び出しを確認し、必要な箇所では既存の比較規則を再現する整列用の値を各版につき一度作る。共通の `Ord` と、更新判定で使う言語別の順序を混同しない。小さな一覧や整列済み入力で追加のメモリが見合うか測る。

### 検証と完了条件

100・1,000・10,000版の整列済み、逆順、固定した乱順で分解回数、確保量、時間を比較する。同順位の原順、build metadata、巨大な数値、非 ASCII、数値のみのプレリリース、PEP 440、Gradle 修飾子を含め、返却順と最終候補を旧処理と照合する。

### 該当箇所

- [src/registry/npm.rs:89-118](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/npm.rs#L89-L118)
- [src/registry/crates_io.rs:290-309](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/crates_io.rs#L290-L309)
- [src/registry/maven_central.rs:301-323](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/maven_central.rs#L301-L323)
- [src/update/version_info.rs:223-235](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/update/version_info.rs#L223-L235)
- [src/update/version_info.rs:468-492](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/update/version_info.rs#L468-L492)
- [src/update/version_info.rs:637-656](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/update/version_info.rs#L637-L656)
- [src/registry/pypi.rs:150-157](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/pypi.rs#L150-L157)
- [src/registry/rubygems.rs:103-109](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/rubygems.rs#L103-L109)
- [src/registry/packagist.rs:125-134](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/packagist.rs#L125-L134)

<a id="issue-30"></a>

## 30　mise の age 例外を併合する際の版の重複判定を高速化する

### 現状と影響

age の例外が有効なツールでは、期限付きと期限なしの一覧を取得し、例外対象の各版を `versions.contains(&version)` で探す。一覧の先頭から `VersionInfo::eq` を通じて両方の文字列を分解する。1,000版すべてが例外対象かつ既存一覧に各1回含まれると、500,500回の等価比較になる。

### 改善案

例外の確認が必要な場合に限り、`VersionInfo` と等価な比較キーを持つ索引で重複を判定する。既存版を優先し、追加する版の元の順序と日付を保つ。生文字列だけをキーにすると同順位の別表記を取り違えるため、現行の等価性をテストに固定する。

### 検証と完了条件

偽 mise で通常一覧と例外一覧の重なりを0・50・100%に変え、比較回数とメモリを測る。明示した1版だけの例外、所有者別の例外、根拠なし、日付欠落、`v` の有無、`+` 以降の違いを含める。別のディレクトリや age で一覧を共有せず、例外のないツールでは2回目の起動を増やさない。

### 該当箇所

- [src/registry/mise_registry.rs:224-249](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/registry/mise_registry.rs#L224-L249)
- [src/update/version_info.rs:223-235](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/update/version_info.rs#L223-L235)
- [src/update/version_info.rs:637-639](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/src/update/version_info.rs#L637-L639)

<a id="measurements"></a>

## 検証記録

### Cargo.lock の依存参照と差し戻し順

[調査した Cargo.lock](https://github.com/owayo/depup/blob/c5a36053e7263d92b6f1a0add5928df063ff838b/Cargo.lock) は67,096バイト、276パッケージで、うち crates.io が275件、名前の重複を除くと271種類。各 `dependencies` を参照元ごとに数えると662参照あり、すべて一意に解決できた。以下は手順を独立に再現して数えた演算回数。Rust バイナリの所要時間は未計測。

- 07 の現行手順は、一致が1件であると確かめるため全 ID を調べる。全参照に対して ID 数を掛けると182,712回。各参照で同名の ID 数だけを足すと706回。索引の作成、文字列操作、メモリの費用は別にかかる。
- 08 は `(name, version)` の辞書順で、すべての crates.io パッケージが監査対象に入る場合を模擬した。各頂点から対象外を経由して到達できる対象も含め、自分自身を除いた集合を両手順で使った。現行の列は自己比較を除いた集合への問い合わせ、提案の列は選んだ頂点から残りの頂点への依存元数の減算だけを数えている。

| 入力 | 現行の包含照合 | 提案の減算 |
|---|---:|---:|
| リポジトリの lock の275件 | 491,853 | 2,631 |
| 降順の鎖100件 | 171,600 | 4,950 |
| 降順の鎖200件 | 1,353,200 | 19,900 |
| 降順の鎖400件 | 10,746,400 | 79,800 |

再現手順は、4頂点の自己辺以外の12辺をビットで表し、0から4,095の全組み合わせに対して対象集合を1から15まで変える。現行は「他の残存対象から到達できない最小の頂点」、提案は「残存する依存元数が0の最小の頂点」を選ぶ。両者とも候補がなければ残りの最小の頂点を選ぶ。各段階の選択を突き合わせ、61,440通りすべてで一致した。Rust への実装後にも同値性を検証する。

### CLI の補助計測

既存の Windows 用 release バイナリ `depup 26.12.113` を使い、リポジトリのルートで対象が空のときの費用を確認した。バイナリは調査コミットより古く、ソースの変更前後を比較した値ではない。各実行は更新0、失敗0、スキップ28、終了コード0だった。

```text
A  depup --rust --dry-run --only depup-perf-no-such-crate --osv --json
B  depup --rust --dry-run --only depup-perf-no-such-crate --osv --json --no-osv-risk-tradeoff
```

A → B → B → A を1組ウォームアップ後、同じ順で10組測定した。PowerShell からのプロセス起動と標準出力の受け取りを含む。JSON の検査は計時外。

| 条件 | 回数 | 最小 | 中央値 | 最大 |
|---|---:|---:|---:|---:|
| A | 20 | 51.30 ms | 53.42 ms | 73.67 ms |
| B | 20 | 48.74 ms | 51.58 ms | 68.24 ms |

分布が重なり、フラグを変えた場合の差から個別の改善効果は判断できない。02・10 の評価では同じソースからビルドした実行ファイルで、同じ設定のまま比較し、lock の解析回数と子プロセスの起動回数も記録する。

<details>
<summary>実行順に並べた各条件20回の計測値（ms）</summary>

```csv
round,A1,B1,B2,A2
1,62.6238,53.3300,52.3000,53.5872
2,52.4829,50.7215,48.7357,66.4393
3,51.8326,51.9561,49.6273,59.2230
4,51.9835,50.4275,65.5378,52.3408
5,52.7390,68.2382,54.8870,53.5802
6,73.6738,61.0304,50.2227,59.4897
7,52.4885,51.1422,66.3560,68.5322
8,52.8581,51.2069,59.3628,70.3148
9,69.4857,50.4958,50.3140,53.2660
10,51.9265,68.1271,49.3471,51.2953
```

</details>

### 既存の計測との関係

- [JSON の計測](benchmarks/json-manifest/README.ja.md) と [Cargo の計測](benchmarks/cargo-manifest/README.ja.md) は1件更新の対照に使える。06 では1ファイルで同時に更新する件数を変える。
- [マニフェスト間の並行処理](benchmarks/manifest-concurrency/README.ja.md) と [OSV の一括照会](benchmarks/osv-querybatch/README.ja.md) は実装済み。16・17・21・22 は初回の判定、再選択、準備、lock 監査を分けて測る。
- [crates.io の取得](benchmarks/crates-io-fetch/README.ja.md)、[HTTP 圧縮](benchmarks/http-compression/README.ja.md)、[同時実行数](benchmarks/version-check-concurrency/README.ja.md) の既存結果と混同しない。外部通信の影響を測るときは同一条件で変更前 → 変更後 → 変更後 → 変更前を繰り返し、各回の値とリクエスト数を残す。
