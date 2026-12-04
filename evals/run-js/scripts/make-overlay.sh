#!/usr/bin/env bash
# モデル別の user-config overlay を作る（Worker のモデルと provider だけが違う設定）。
#   <outdir>/config.toml                 利用者の config.toml。ルートの include は、利用者の include を読み込み側と同じ規則（順序・glob・重複除外）で解決した
#                                        ファイルの複製 config.d/inc-NNN.toml を順に並べ、最後に config.d/zz-worker.toml を足したものに置き換える。秘密値は入っていない。資格情報は keyring
#   <outdir>/config.d/inc-NNN.toml       利用者の include が指していたファイルの複製（評価の間、元のファイルは読まない・書かない）
#   <outdir>/config.d/zz-worker.toml     評価専用 route `eval-pinned` と [agents.worker] の割り当て、[tools.run_js] scopes = ["worker"]
#                                        （既定の scopes は worker:wide / worker:focused だけで、カテゴリ無しの `evorch run --role worker` には run_js が出ない。
#                                          評価の条件を変えないよう Worker の全カテゴリとカテゴリ無しに出す）
# 使い方: scripts/make-overlay.sh <profile> <model-id> <effort> <outdir>
#
# <outdir> はまだ存在しない場所を指す。既存のディレクトリ・ファイル・リンク（宛先のない symlink も）は、空でも
# 何も書く前に拒否する（元の設定や、リンク先のファイルを上書きしない）。出力先は元の設定ディレクトリの中と、
# このリポジトリの作業ツリーの中にも置けない。作るのは自分だけが読める新しいディレクトリで、組み立てに失敗しても何も消さず、残した場所をエラーで示す（手で消す）。
#
# 組み立てと検査は crates/config の example eval_overlay が行う（シェルで include を解釈しない）。作った設定を
# 読み込み側と同じ厳格さで読み、指定の provider が定義されていることまで確かめる。
# EVORCH_OVERLAY_HELPER に作成済みの実行ファイルを指定すると cargo を使わない。
#
# provider の固定: 利用者の config.toml の route（例 gpt-luna+fast）は候補を [codex-work, codex-personal]
# の順に持ち、先頭の *-work に解決されてしまう。そこで zz-worker.toml に候補が 1 件だけの route
# `eval-pinned`（profile と model を明示）を定義して Worker に割り当てる。候補が 1 件なので他の profile
# へのフェイルオーバーも起きない。profile は subscription の codex-personal / claude-personal のみ許可する。
# 元の config.toml: $EVORCH_CONFIG_SRC（既定 ${XDG_CONFIG_HOME:-$HOME/.config}/evorch）/config.toml
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
usage="usage: $0 <profile> <model-id> <effort> <outdir>"
profile=${1:?$usage}
model=${2:?$usage}
effort=${3:?$usage}
outdir=${4:?$usage}
src_dir=${EVORCH_CONFIG_SRC:-${XDG_CONFIG_HOME:-$HOME/.config}/evorch}

valid='^[A-Za-z0-9._+-]+$'
[[ $profile =~ ^(codex|claude)-personal$ ]] \
  || { echo "profile は codex-personal か claude-personal のみ（*-work や API キーの profile は使わない）: $profile" >&2; exit 2; }
[[ $model =~ $valid ]] || { echo "model-id が不正: $model" >&2; exit 2; }
[[ $effort =~ $valid ]] || { echo "effort が不正: $effort" >&2; exit 2; }
[ -f "$src_dir/config.toml" ] || { echo "$src_dir/config.toml がない（EVORCH_CONFIG_SRC で指定できる）" >&2; exit 2; }
[ ! -e "$outdir" ] && [ ! -L "$outdir" ] \
  || { echo "overlay の出力先が既にある（既存の場所は使わない）: $outdir" >&2; exit 2; }

repo=$(git -C "$here" rev-parse --show-toplevel 2>/dev/null || true)
forbid=()
[ -z "$repo" ] || forbid=(--forbid "$repo")

if [ -n "${EVORCH_OVERLAY_HELPER:-}" ]; then
  helper=("$EVORCH_OVERLAY_HELPER")
else
  [ -n "$repo" ] || { echo "リポジトリの中から実行するか EVORCH_OVERLAY_HELPER を指定する" >&2; exit 2; }
  helper=(cargo run --offline --quiet --manifest-path "$repo/Cargo.toml" -p config --example eval_overlay --)
fi
"${helper[@]}" --source "$src_dir" --profile "$profile" --model "$model" --effort "$effort" \
  --out "$outdir" "${forbid[@]}" >&2
echo "$outdir"
