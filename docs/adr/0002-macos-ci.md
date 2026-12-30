# 0002 macOS の検査とビルドを同じ CI ジョブで実行する

2026-12-30 採用

## 背景

macOS の検査と Apple Silicon 向けのビルドを分けると、CI の実行ごとに macOS ランナーを 2 回確保する。さらに全ターゲットのビルドが macOS の検査を待つ。[PR #433 のマージ後の実行](https://github.com/owayo/depup/actions/runs/52623350039)では、Ubuntu の検査が通っても macOS ランナーを確保できず、全ターゲットのビルドを見送った。

## 決定と影響

[CI](../../.github/workflows/ci.yml) の `quality` は Ubuntu で実行する。通過後は 6 ターゲットを並行してビルドし、macOS のジョブで `make setup` と `make ci` を済ませてから Apple Silicon 用のバイナリを作る。

macOS ランナーの確保は 1 回で済む。macOS の検査が失敗するとそのビルドは止まり、CI 全体も失敗する。Linux と Windows のビルドは macOS の空きを待たずに進む。

## 見送った案と見直す条件

ジョブを直列に並べても、ランナーはジョブごとに必要になる。Ubuntu だけで検査すると、[pip の設定ファイルの探索](../../src/manifest/native_age/pip.rs)など、macOS 固有の処理をその環境で確かめられない。macOS の配布対象が増えた場合や、検査とビルドを合わせた実行時間がジョブの制限に近づいた場合は、分け方を見直す。
