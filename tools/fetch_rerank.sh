#!/usr/bin/env bash
# 下载一体化重排模型和署名。默认也下载基准对照所需的 8M/25M 权重。
# 用法:tools/fetch_rerank.sh [--unified-only] [输出目录]
set -euo pipefail
unified_only=false
if [[ "${1:-}" == --unified-only ]]; then
  unified_only=true
  shift
fi
OUT="${1:-data/rerank}"
mkdir -p "$OUT"

TAG="${RERANK_TAG:-rerank-v2}"
BASE_URL="https://github.com/ukjent7/chinese-ime-lm/releases/download/${TAG}"
# 一体化决策模型随安装包捆绑。不走 v* 标签,避免触发输入法发版流水线。
UNIFIED_URL="https://github.com/ukjent7/lueying/releases/download/rerank-unified-v1"

fetch_from() {
  local base="$1" sha="$2" name="$3"
  local target="${OUT}/${name}"
  if [ -f "$target" ] && echo "${sha}  ${target}" | sha256sum -c --quiet 2>/dev/null; then
    return
  fi
  curl -fsSL --retry 5 --retry-delay 15 -o "${target}.part" "${base}/${name}"
  echo "${sha}  ${target}.part" | sha256sum -c --quiet
  mv "${target}.part" "$target"
}

fetch() {
  fetch_from "$BASE_URL" "$1" "$2"
}

if ! "$unified_only"; then
  fetch 19c04188e2ee102bd264925e3ba0a329960de9b70eefcfc87ad95161a665e96c rerank-8m.ort
  fetch 33e2b903a0d576730488864a007e67d518d8c7123572e6f4f77a80487fb5eda5 rerank-8m.model.json
  fetch d7fb2e70de9f0c2c65b822a8fbf604655bfef6d0dcd8f1975d73f1cd5ea7f038 rerank-8m.vocab.json

  fetch e2d97b943aa727d01f6efa9c48dde1ffcac079a2b5168564ffbdc5ab7146d922 rerank-25m.ort
  fetch fdeb4f150fd6a9f937b130ccef4f3248436a9b783202e125fd0a2d1fe3661283 rerank-25m.model.json
  fetch d7fb2e70de9f0c2c65b822a8fbf604655bfef6d0dcd8f1975d73f1cd5ea7f038 rerank-25m.vocab.json

  fetch cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30 LICENSE
fi
fetch e120d424d4d7d8cc006c7adcd02a748e83a07cdae8f35f31fefd431e56168d1e NOTICE

fetch_from "$UNIFIED_URL" 9da991a9019e09423e78323c844791ec90893935fe5ae7492378fb30069eee6c rerank-unified.safetensors
fetch_from "$UNIFIED_URL" 0f307ac919fdc137a1a40c9b25e775ed7cd6d91756f4566a4d4bcda0d1950033 rerank-head.safetensors
