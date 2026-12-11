#!/usr/bin/env bash
# 下载掠影词典与搭配表,钉住 lueying-dict 的 Release 标签与 sha256。
# 用法:tools/fetch_dict.sh [输出目录]
set -euo pipefail

OUT="${1:-data}"
mkdir -p "$OUT"

TAG="v0.3.0-beta.1"
BASE="https://github.com/ukjent7/lueying-dict/releases/download/${TAG}"

# 下到 .part 再改名:失败时不留下一个看着齐全的半截文件。
# 已有文件哈希匹配时直接复用,缓存恢复后不必重新下载。
fetch() {
  local sha="$1" name="$2"
  local target="${OUT}/${name}"
  if [ -f "$target" ] && echo "${sha}  ${target}" | sha256sum -c --quiet 2>/dev/null; then
    return
  fi
  curl -fsSL --retry 5 --retry-delay 15 -o "${target}.part" "${BASE}/${name}"
  echo "${sha}  ${target}.part" | sha256sum -c --quiet
  mv "${target}.part" "$target"
}

# PYD4 是发布格式:词池定长 3 字节/字、桶索引改音节位图,体积约为 PYD2 的三成,
# 服务端、设置、打包和安装器使用 PYD4。
fetch 9b5e0ba25c8ed4a217f1dd323d45958e26595a15a663b613da6cd65b9e7cb5df main.pyd4
fetch 48c9d38820a85635ade981047725a01146db404a613ab9741beab4ffe11d0545 collocation.bin
