# 基准数据卡（bench-data-v1）

这份卡说明：基准用了哪些数据、怎么选、哪些是公开/私有、哪些数字不能外推。  
机器可校验的版本在 `tools/bench_data_manifest.json`，`tools/check_bench_data.py` 会核对
行数、字节数和 sha256；CI 每次准确率门禁都会跑。

- 卡版本：`bench-data-v1`
- 更新日期：2026-11-30
- 公开 15 个语料文件 + 1 个加密私有归档
- 公开套件由固定 manifest 选例；manifest 见 `tools/bench_accuracy.py` 的 `MANIFESTS`

## 1. 文件清单

| 文件 | 行数 | 角色 | 来源 |
|---|---:|---|---|
| `dicts/eval-shared-v1.tsv` | 1544 | 共享 dev/test 源 | msime/WindInput、rime-frost、C4-neutral、sentences-ctx-v1 |
| `dicts/eval-v2-dev.tsv` | 7746 | 开发 | legacy v2 |
| `dicts/eval-v2-test.tsv` | 7122 | 公开测试池 | legacy v2 |
| `dicts/eval-v3-dev.tsv` | 2000 | 开发 | legacy v3 |
| `dicts/eval-v3-test.tsv` | 2000 | 公开测试池 | legacy v3 |
| `dicts/eval-dev-v4.tsv` | 3600 | 开发 | v4 |
| `dicts/eval-extra-v1.tsv` | 2894 | 公开补充/重合格查 | 混合 |
| `dicts/eval.txt` | 80 | 旧整句评测 | legacy |
| `dicts/eval-words.tsv` | 2998 | 旧词级评测 | legacy |
| `dicts/eval-clean-extra.tsv` | 247 | 共享源：日常 | msime+WindInput |
| `dicts/eval-context.tsv` | 100 | 共享源：上下文 | sentences-ctx-v1 |
| `dicts/eval-frost.tsv` | 93 | 共享源：白霜 | rime-frost |
| `dicts/eval-neutral.tsv` | 1105 | 共享源：中立难例 | C4-neutral |
| `dicts/eval-probes-v1.jsonl` | 16 | 探针设计审查 | 人工整理 |
| `dicts/mini.txt` | 101 | 内置场景固定词表 | 内部 |

完整 sha256/字节数见 `tools/bench_data_manifest.json`。共享语料的生成规则在
`tools/bench_shared.py`；判定归一化是 `其它→其他`、`她/它→他`、`地/得→的`。

## 2. 套件怎么选

- **nightly**：`eval-v2-dev`、`eval-v3-dev`、`eval-shared-v1` 按 quota 选
  segment/noise/mixed/daily/clean，共 2000 条。
- **release**：`eval-v2-test`、`eval-v3-test` 按同一 quota 选 2000 条，并排除
  已知 key+gold/context 重叠；仍会标记 `same_key_gold_only`。
- `eval-extra`、`eval.txt`、`eval-words` 只作为公开暴露/重合格查，不直接当最终
  准确率。
- 调参、改阈值用 dev；test 标签冻结。改期望必须写原因，不能为了消红。

公开 test 文件在仓库里可见，所以 release 的公开部分也不是独立 holdout；
真正没被日常 CI 看过的只有私有归档。

## 3. 私有 holdout

| 项 | 值 |
|---|---|
| 归档 | `dicts/eval-private.tar.gpg` |
| 版本 | v1 |
| 旋转日期 | 2026-11-29 |
| 内容 | `eval-private-dev.tsv`、`eval-private-test.tsv` |
| 密钥 | 环境变量 `EVAL_KEY`，只在发版/字典作业注入 |
| 归档 sha256 | `04a7569b71bcbda91f7b5e3d54aa59bf46b110d30ec12e87832346ba8b069b0f` |

规则：

- 不提交解密后的文件、逐条结果或明文样本；`tools/bench_shard.sh` 只把私有结果
  写成 `.gpg`。
- 私有 `dev` 可用于排查；`private-test` 只在发版验收时跑，不能拿来调参。
- 没有 `EVAL_KEY` 时 CI 只跑公开套件；这不等于私有验收通过。
- 归档哈希由数据卡校验；内容正确性无法在无密钥环境验证。

### 旋转私有 holdout

1. 在仓库外生成新的 `eval-private-dev.tsv` / `eval-private-test.tsv`，打 tar 后用
   `EVAL_KEY` 对称加密成新的 `eval-private.tar.gpg`。
2. 替换归档，更新 `tools/bench_data_manifest.json` 里的 `private.version`、
   `private.rotated`、`private.contents`。
3. 运行 `python3 tools/check_bench_data.py --update` 重算哈希，审查 diff。
4. 用 `EVAL_KEY` 跑一次发版/字典作业，确认私有 dev/test 都能解密和评分。
5. 旧 holdout 不再用于门禁；保留版本/日期记录，不把旧样本重新塞回新 test。

## 4. 已知限制

- 2000 条是功效有限的固定集；单条变化约 0.05pp，不能拿 1～2 条当结论。
- gold 是代理标签，不是每个用户的真实选择；KySS 假设用户总能找到 gold。
- 公开 test 已暴露；release 的独立性弱于私有 test。
- 没有真人标注一致性/IAA；类别是规则分组，不是人工能力标签。
- 私有归档无密钥时只能校验“文件没变”，不能校验“内容没过期”。
- 用户语料 `eval-user-*` 及其结果按私密数据处理，不进入本数据卡的公开统计。

## 5. 维护

```bash
# 校验数据卡与真实文件
python3 tools/check_bench_data.py

# 有意更新数据后重算
python3 tools/check_bench_data.py --update
```

任何语料内容变化都应换文件名/版本、更新 `MANIFESTS` 和数据卡；不要静默改行。
