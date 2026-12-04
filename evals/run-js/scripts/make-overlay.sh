#!/usr/bin/env bash
# モデル別の user-config overlay を作る（Worker のモデルと provider だけが違う設定）。
#   <outdir>/config.toml                 利用者の config.toml のコピー。ルートの include には、元の要素（順序のまま。相対パスは元のディレクトリ基準の絶対パスにする）の後ろに "config.d/zz-worker.toml" を足す（include が無ければ 1 行足す）。秘密値は入っていない。資格情報は keyring
#   <outdir>/config.d/zz-worker.toml     評価専用 route `eval-pinned` と [agents.worker] の割り当て、[tools.run_js] scopes = ["worker"]
#                                        （既定の scopes は worker:wide / worker:focused だけで、カテゴリ無しの `evorch run --role worker` には run_js が出ない。
#                                          評価の条件を変えないよう Worker の全カテゴリとカテゴリ無しに出す）
# 使い方: scripts/make-overlay.sh <profile> <model-id> <effort> <outdir>
#
# provider の固定: 利用者の config.toml の route（例 gpt-luna+fast）は候補を [codex-work, codex-personal]
# の順に持ち、先頭の *-work に解決されてしまう。そこで zz-worker.toml に候補が 1 件だけの route
# `eval-pinned`（profile と model を明示）を定義して Worker に割り当てる。候補が 1 件なので他の profile
# へのフェイルオーバーも起きない。profile は subscription の codex-personal / claude-personal のみ許可する。
# 元の config.toml: $EVORCH_CONFIG_SRC（既定 ${XDG_CONFIG_HOME:-$HOME/.config}/evorch）/config.toml
# 生成物はリポジトリにコミットしない（このリポジトリの作業ツリー内への出力は拒否する）。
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

existed=0; [ -e "$outdir" ] && existed=1
mkdir -p "$outdir"
outdir=$(cd "$outdir" && pwd)
# 出力先が元の設定と同じ実体なら、何も書かずに断る（元の config.toml を上書きしない）。
if [ "$src_dir" -ef "$outdir" ] || [ "$src_dir/config.toml" -ef "$outdir/config.toml" ]; then
  [ "$existed" -eq 1 ] || rmdir "$outdir" 2>/dev/null
  echo "overlay の出力先が元の設定と同じ場所: $outdir" >&2
  exit 2
fi
repo=$(git -C "$here" rev-parse --show-toplevel 2>/dev/null || true)
if [ -n "$repo" ]; then
  case "$outdir/" in
    "$repo"/*)
      [ "$existed" -eq 1 ] || rmdir "$outdir" 2>/dev/null
      echo "overlay をリポジトリ内($repo)に作ってはいけない: $outdir" >&2
      exit 2 ;;
  esac
fi

# config.d は自動では読まれない。元の include を保ったまま、評価用レイヤーを最後に足す。
# 先に別ファイルへ作り、できてから置き換える（途中で失敗しても outdir の config.toml は壊れない）。
src_dir=$(cd "$src_dir" && pwd)
mkdir -p "$outdir/config.d"
tmp=$(mktemp "$outdir/.config.toml.XXXXXX")
trap 'rm -f "$tmp"' EXIT
entries=$(perl "$here/overlay-include.pl" "$src_dir/config.toml" "$src_dir" "$tmp" "config.d/zz-worker.toml") \
  || { echo "$src_dir/config.toml の include を読めない" >&2; exit 2; }
# provider は本体にも、include したファイルにもありうる。
found=0
grep -q "^\[providers\.$profile\]" "$src_dir/config.toml" && found=1
while [ "$found" -eq 0 ] && IFS= read -r entry; do
  [ -n "$entry" ] || continue
  entry=${entry/#\~\//$HOME/}
  for file in $entry; do
    [ -f "$file" ] && grep -q "^\[providers\.$profile\]" "$file" && found=1
  done
done <<< "$entries"
[ "$found" -eq 1 ] || { echo "$src_dir/config.toml と include したファイルに [providers.$profile] がない" >&2; exit 2; }
chmod 600 "$tmp"
mv -f "$tmp" "$outdir/config.toml"
printf '[[routing.routes.eval-pinned]]\nprofile = "%s"\nmodel = "%s"\n\n[agents.worker]\nmodels = [{ route = "eval-pinned", reasoning_effort = "%s" }]\n\n[tools.run_js]\nscopes = ["worker"]\n' \
  "$profile" "$model" "$effort" > "$outdir/config.d/zz-worker.toml"
echo "$outdir"
