# Phase 3 评测工具

从仓库根目录运行。历史口径与文件摘要见 protocol.md 和 manifest.json。
只核验既有白名单，不从套件重建切分。默认校验三列、唯一行号、折名、跨折簇和 SHA。
提供 --suite 时还检查每个白名单行恰好出现一次、簇相符，忽略白名单之外的行。

```sh
python3 tools/eval_scaffold/check_splits.py --suite ../redesign/phase1-eval/eval-suite-v1.jsonl
python3 tools/eval_scaffold/test_e1.py
```

## E1 内部动作池

```sh
mkdir -p target/eval/private
cargo run --locked -p lueying-bench --example e1_export -- \
  --suite ../redesign/phase1-eval/eval-suite-v1.jsonl --splits tools/eval_scaffold/splits.tsv \
  --fold fit --assets /tmp/opencode/p2-eval/after/data/1 \
  --category clause-full --out target/eval/private/full.jsonl
```

仅支持 fit。按 splits 中的 dev 行号取套件记录，检查簇、洁净标记、重复与缺行，
按 row_id 排序写新文件。省略 --category 取全部 fit；也可指定原始类别如 clause-full-writing。
默认不取答案；--with-target 在求解后单独关联 expected 到 target_text，仅供私有评估。
--left-context 只重算左文相对中性历史的前四步增益，空历史和纯 BOS 返回 null。
冷启动求解始终使用全拼、默认设置、无个人库、无左文。输出不含左文原文。

- first_window 是实际首窗。pool 下标为 P 名次：对有效动作使用原分类，排序只关闭被拒词典降权，
  每个效果保留第一个解释。cut、segment_ends 均为键串字节位置。before_compositions /
  after_compositions 是组合门控前后理由，route / reason 是投影分类结果。
- p0_status 按原解释先判 rejected (Abstain)、deferred (PassLater)，再按同效动作首位判 first，
  其余为 other。p0_window_index 记录同效动作实际位置（从 0 起），可能由另一解释获得。
  空池保留请求，candidate_text、pool_rank 和状态为空。
- 完整非别名 P[0] 的 margin 为其分数减去 P 中最强不同完整非别名效果的分数，
  无可比对手时为 null。rival_rank 指向该项。两项均附 lm：首字单列，转移统计从第二字起，
  min_join_gain 是每个内部分界重启最多四步后得到的最小连续收益，单字为 null。
- 对接下一节时使用带 --with-target 的私有输出，先选有 P[0] 的行。
  arm_scores_json={}、disagreement_tags=unscored 表示尚未评分，正式抽样前由评估层填入。
  仅 public 目录中的盲卷可对外交付。

## E1 Stage A

输入是上游已选出的 JSONL，每行一个对象。下例为合成数据。
历史位置数组缺少评测者信息，不能直接作为输入。禁止重用已消耗的 audit 做认证。

```json
{"row_id":"demo:1","cluster_id":"c1","fold":"fit","category":"clause-full","pool_rank":0,"candidate_text":"甲","target_text":"乙","arm_scores_json":{"M":0.96,"B":0.91},"disagreement_tags":"M_admit_only"}
```

```sh
python3 tools/eval_scaffold/export_blind.py --stage text_only \
  --pool private/selected.jsonl --key private/e1-key-v1.tsv \
  --out public/e1-blind-v1.jsonl --prompt-sha256 "$FROZEN_PROMPT_SHA256"
python3 tools/eval_scaffold/validate_e1.py --blind public/e1-blind-v1.jsonl \
  --manifest private/e1-key-v1.manifest.json --require-kind model \
  --labels private/e1-labels-m1.jsonl --labels private/e1-labels-m2.jsonl
python3 tools/eval_scaffold/validate_e1.py --blind public/e1-blind-v1.jsonl \
  --require-kind human --consent-ledger private/ledger.jsonl \
  --labels private/e1-labels-h1.jsonl --labels private/e1-labels-h2.jsonl
```

只交付 public 下的盲卷。key 带表头，列序按 §5.1。导出全部输入行，按 blind_id 排序，
冻结输入摘要及已有分层标记。可重复指定 --prompt-sha256，模型交付前独立登记。
模型校验传 --manifest 核对卷和提示词。省略该参数只校验格式，不能证明冻结时点。
上游负责 P[0] 资格和 M/B ≥95% 分歧抽样、同放同拒等量对照、A 正对照与受扰层分离。
本工具不求解、不生成标签、不推断评分人身份、不出质量证书。

台账每行形如 `{"consent_ref":"c1","annotator_id":"h1","trained":true,"active":true}`。
真人标签也须有 consent_ref 和 trained。每份标签限一个身份，仲裁引用同批两条真人原判。
同一次校验检查全部传入文件的 ID 交集，模型侧可另传真人台账查冲突。
混合运行非零退出，--certify 不允许仅凭格式发证。不同批次须在评测侧维护身份与交付记录。

## L1

```sh
cargo run --offline --locked -p lueying-bench --example process_replay -- \
  --cases tools/eval_scaffold/cases/process-v1.jsonl --assets /tmp/opencode/p2-eval/after/data/1 \
  --out target/eval/process-report.jsonl --mismatch target/eval/mismatch.tsv
```

使用独立目录中唯一的 V1 StatBrain 代，服务端通过自身 release loader 加载，个人库为 volatile。
只读资产。每行一个用例，末行汇总。断言不匹配时仍输出全部报告并返回 1。
期望为 null 表示该字段不断言。page.index、pick.index 和绝对高亮均从 0 起算。
服务端只公开页内高亮，不公开光标，绝对高亮和光标由 core-session 观测。
服务端起始为空，core-session 可设初始 raw 和 cursor。仅支持 L1 的 compose 初态。
type 逐键，key 的 letter/punct/digit 用 value 传参。tsf 单列跳过，真机另验。

- cold 逐次清缓存对照整页文字和 cut。initial.pin 为个人库读音和词面，需 grant.personal。
- first=词面 检查首位。reachable=词面 在末步 Tab 后遍历查音页，检查唯一性、旧版本拒选和往返。probes.found_page 沿服务接口从 1 起算。
- selection_roundtrip 比较翻页返回时的页内高亮。focus_draft 与 focus_epoch 检查草稿作废和提交元数据中的焦点代次。revoke 在 Context 前预试 Space 后撤权并重送旧请求。
- ctrl 在 win-keys 层用 is_segment_key 检查字母快捷键。未测时序、像素和 ACK 后文档状态。
