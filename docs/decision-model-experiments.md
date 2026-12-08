# 掠影决策模型实验索引

> **读前必读**：本文所有「现有产品 / 生产基线」指的是 **8M+25M 级联**，那条路径**已下线**。
> 当前产品是单阶段决策模型（`decide_unified_realtime` + `crates/rerank/src/decision.rs`），
> 全局口径见 [ARCHITECTURE.md](../ARCHITECTURE.md)。本文的价值是**别重做这些实验**，不是描述现状。

目标是用体积更小、响应更快的方案接替 Windows 的 8M 和 25M。验收同时看首选、合理候选的可达性、误删、选词成本和延迟。根据用户反馈，单份 25M 的体积和仅重排的耗时已超过可接受范围，只保留它作离线准确率对照。复用已有小模型和权重做同路径回放，先测排序质量及耗时，再测加入删词后的误删和额外耗时。已经训练的页级决策模型仍需解决排序失分和误删。

## 从这里查

| 问题 | 入口 |
|---|---|
| **已下线的旧路径**怎么选候选 | [Windows 同步](../platforms/windows/server/src/sync_rerank.rs) · [Windows 停顿](../platforms/windows/server/src/settle.rs) · [共享决策函数](../crates/core/src/session.rs) · [生产口径复核](../target/decision-e2e/HANDOFF-RECHECK.md) |
| 以前的决策模型怎么训 | [System One](../tools/phrase_fit/contrast/SYSTEM_ONE.md) · [同键训练名单和输入消融](../tools/phrase_fit/contrast/SYSTEM_ONE_2.md) · [v38 排序及删词训练](../tools/phrase_fit/contrast/system_one_10m_fit.py) · [主干解冻复核](../target/decision-e2e/DIAGNOSIS.md) |
| 怎样减少噪声候选、保护合理项 | [删词标签和历史结果](../tools/phrase_fit/contrast/VETO_PILOT.md) · [剪枝风险校准](../tools/phrase_fit/contrast/RANK_ABSTENTION.md) · [52 页只删不补](../target/decision-e2e/page-ab/page-vacancy-report.json) |
| 目标在哪一步丢了 | [候选提名](../tools/phrase_fit/contrast/RECALL_INTENT.md) · [输入路径](../tools/phrase_fit/shape_shortlist/PATHS.md) · [归因复核](../target/decision-e2e/HANDOFF-RECHECK.md) · [分段选择回放](../target/decision-e2e/span-route-report.json) |
| 只留一份 25M 的结果 | [单模型资产、两版训练与回放](../target/decision-e2e/single-decision/REPORT.md) · [76 句外部回放](../target/decision-e2e/single-decision/external/report.json) |
| 用哪把尺子验收 | [基准设计](benchmark-design.md) · [数据卡](benchmark-data.md) · [旧实验重跑清单](benchmark-reevaluation.md) · [冻结基线工具](../tools/freeze_accuracy_base.py) |

## 生产基线和已试策略

| 实验 | 可复用结论 |
|---|---|
| E6–E8 窗口加深、预筛级联、空上文融合 | 主仓已有窗口加深和 8M 预筛、25M 裁决。历史 E7+E8 从 70.31% 到 71.97%，可作路径机制证据。以后比较新预筛，把级联放进对照。 [旧实验总账](../../experiments-log-2026-11-26-27.txt) · [停顿实现](../crates/rerank/src/lib.rs) |
| E5/E9 门控、融合与解码反复试验 | 已测过首位差距、两模型共识、读音软硬门、近重复去重、简单分数融合、联合窗口。停顿整句重解、跨上下文缓存和宽束也有失败记录。再次复做需要新的机制或单独分组。 [旧实验总账](../../experiments-log-2026-11-26-27.txt) |
| 有无上文、同步与停顿 | Windows 默认有上文才用 8M 同步，停顿后由 25M 选择。只配 8M 时它可在停顿兜底。旧 attribution 曾在空上文强开 8M，还把中途答对、停顿后被换掉的项算成最后答对。旧 399/600 重算是 376/600。 [接手复核](../target/decision-e2e/HANDOFF-RECHECK.md) |
| 单模型模式与选择性跳过 25M | Windows 设置已经有双模型、仅 8M、仅 25M。已有按 8M 分差和修正候选决定是否跳过 25M 的可选路径，默认关闭。复用设置和现有测试作为选择性运行的对照。 [Windows 配置](../platforms/windows/server/src/config.rs) · [分差门控和测试](../crates/core/src/session.rs) |
| 用一份 25M 兼做预筛和最后裁决 | 同一批 997 条有上文用例上，双模型 733，25M 单独裁决 721，25M 兼任预筛和裁决 730。另 76 条外部有上文用例逐条正确性相同，都是 71。仅 25M 的资产目录已实跑。证据限于离线停顿首选。 [回放入口](../crates/bench/src/prod_order.rs) · [单模型报告](../target/decision-e2e/single-decision/REPORT.md) |
| 固定 25M 分数加线性排序和删词 | 最近的低成本对照。补构造手误监督后，空上文噪声 314→388，有上文 733→614。上行的 730 来自原生预筛和裁决，未调用两个线性头。模型资产账 39.25→30.93 MB，完整接线与逐键性能待验证。 [单模型报告](../target/decision-e2e/single-decision/REPORT.md) |

## 排序、匹配意图与联合训练

| 实验族 | 已有证据与资产 |
|---|---|
| v1–v11 搭配、语义、同键偏好 | 词对计数、语义类、ARPA、8M 词界、遮词 BERT、TED 字符频次与同键偏好均有固定池对照。局部样例改善难以迁移，低频和语料未见也可能是合理候选。 [首页实验](../tools/phrase_fit/README.md) · [同键偏好](../tools/phrase_fit/contrast/README.md) · [相对搭配增益](../tools/phrase_fit/junction_gain/README.md) |
| v12–v21 小学生、稳健换首与从零训练 | 做过教师配对、两两偏好、列表损失、困难保留样本、直接比较竞争字、特征拆分、冷启动和先预训练再学排序。部分组能救回样例，大范围强换首或降低限制常有误伤。 [教师标注](../tools/phrase_fit/contrast/DISTILL.md) · [冻结 8M](../tools/phrase_fit/contrast/STUDENT.md) · [整名单](../tools/phrase_fit/contrast/LISTWISE.md) · [困难保留](../tools/phrase_fit/contrast/PROTECT.md) · [特征](../tools/phrase_fit/contrast/FACTOR.md) · [从零](../tools/phrase_fit/contrast/SCRATCH.md) · [预训练](../tools/phrase_fit/contrast/PRETRAIN.md) |
| v22–v25 换首裁判和 109 万参数学生 | 做过合成反事实、首位否决加补位、固定前两个提名、保持和弃权。仅否决首位会引入坏补位，少量 TED 弱监督版本未通过。可复用提名与是否应换首的独立观测。 [反事实](../tools/phrase_fit/contrast/SYNTHETIC.md) · [否决补位](../tools/phrase_fit/contrast/VETO.md) · [固定提名](../tools/phrase_fit/contrast/DECISION.md) · [学生](../tools/phrase_fit/contrast/DECISION_STUDENT.md) |
| v30 从零训练的候选组学生 | 两个约 8.14M 参数模型分别学金标和金标加 25M 蒸馏。320 条固定前八候选对照中，两版原始命中为 92、102，现有 8M、25M 为 233、235。开发集选出的保守门控让两版在评测中都弃权，提供了从零训练的失败对照。 [旧首屏排序实验](../tools/phrase_fit/contrast/SYSTEM_ONE.md) · [冻结名单和权重](../target/phrase-system-one-v30/) |
| v30–v34 System One 冻结名单与残差排序 | v34 用 8M 内部特征和 25M 教师训练列表头。固定 96 名单上有收益，旧 nightly 的 1,997 条混入训练重合。去重后 969 条为 570→625。约 6 万参数标量头固定窗口 test 的 320 条为 239，带旧 dev 门槛为 241。完整 Windows 路径需要同路比较。已有文本单独、KL、配对和列表监督对照。 [早期结果](../tools/phrase_fit/contrast/SYSTEM_ONE_HEAD96.md) · [去重与消融](../tools/phrase_fit/contrast/SYSTEM_ONE_2.md) · [候选名单](../target/system-one-compact/) · [已训权重](../target/phrase-system-one-v34/head96.pt) |
| v36–v37 联合结构和困难意图教师 | 已有共享表示、排序与删词两个输出、joint 和 PCGrad 产物。v37 教师可区分「合理但不合此处意图」，在按构造旧首位全错的 300 个难例中救回 180。旧 8M cross-encoder 验证从 29.5% 到 31.1%，增样提升有限。难例成绩与普通输入分开记录。 [联合训练](../tools/phrase_fit/contrast/system_one_joint.py) · [PCGrad](../tools/phrase_fit/contrast/system_one_pcgrad.py) · [教师难例](../tools/phrase_fit/contrast/TEACHER_RANK.md) · [权重](../target/phrase-system-one-v36/) |
| v38 从零底座、页模型及解冻蒸馏 | 已有底座、页内注意力、位置盲和候选独立变体。解冻后配对 0.747→0.820，低于 8M 0.910、25M 0.966。配对主要测合理项和硬凑项，首选和可达性要另查。删后按旧排序输出重排丢目标，换头、深候选回填和分差扫描也有旧结果。 [底座](../tools/phrase_fit/contrast/system_one_10m.py) · [训练](../tools/phrase_fit/contrast/system_one_10m_fit.py) · [复核](../target/decision-e2e/DIAGNOSIS.md) · [解冻权重](../target/decision-e2e/pair-rank/lmkd-full.pt) |
| 共用语料的独立分支 | mixed-20k 先移除词频第一，测次选组内的选择。full-720 保留原首位，测试词频 85.06%→两阶段策略 88.64%。两者都缺同一 Windows 双模型强基线。另有纯上下文残差的对照协议及量化主干。 [Colab 结果](../../../work/decision-eval-kaggle/RESULTS.md) · [残差协议](../../../work/decision-eval-kaggle/PREREGISTRATION.md) · [训练资产](../../../work/decision-train/) |
| 冻结语言模型残差 | v38 原版和微调版叠加上下文残差的实验已经在 Colab 跑完。100 条有上文用例，所有预注册系数均为 93/100，逐条归一化命中零救回、零改错。旧词典门禁曾用过同一语料。该实验与 full-720 有各自的候选生成和基线。 [冻结窗口](../target/decision-e2e/dual-replay.jsonl) · [逐行结果](../target/decision-e2e/predictions.jsonl) · [汇总](../target/decision-e2e/report.json) |

已有训练的关键差别在监督目标。v38 训练脚本仍从每条候选的 25M 语言分读教师标签。旧诊断已见到只加 keep/remove 配对损失、拿掉排名特征和候选独立头的对照，均未解决首页质量。旧交接建议抓完整 Windows 融合顺序监督全量训练。这条对照已补跑并完成。共录制 4,147 条训练输入，3,760 组共同训练；387 条留出中，学原 25M 顺序为 142，学 Windows 最终顺序为 141，原双模型为 246。仅换教师未解决当前学生的排序问题。 [生产顺序实验](../target/decision-e2e/production-teacher/REPORT.md) [v38 训练代码](../tools/phrase_fit/contrast/system_one_10m_fit.py) · [配对训练记录](../target/decision-e2e/pair-rank/) · [52 页复核](../target/decision-e2e/DIAGNOSIS.md)

注意两个旧分数的归属。v38 训练代码里的 s8 来自 v38 学生自己的字符模型，候选转储里的 lp8 来自生产 8M。比较指标时需要带上模型和候选窗。 [v38 训练代码](../tools/phrase_fit/contrast/system_one_10m_fit.py) · [候选转储](../crates/bench/src/pool_dump.rs)

需要复用早期对照时，可以直接查[固定池整串语义](../tools/phrase_fit/contrast/SEMANTIC.md)、[直接比较竞争字](../tools/phrase_fit/contrast/COMPARE.md)、[宽名单复核二选一](../tools/phrase_fit/contrast/FULL_BALLOT.md)、[扩大教师标注](../tools/phrase_fit/contrast/SCALE.md)、[25M 增益拆账](../tools/phrase_fit/contrast/AUDIT25.md)和[单线程前向原型](../tools/phrase_fit/contrast/LATENCY.md)。最后一项测的是随机初始化模型的热前向和编码开销，用于估算计算量。它没有覆盖词库解码、线程排队和用户操作。

## 删词、候选覆盖与实际选择成本

| 已有实验 | 复用与边界 |
|---|---|
| v23–v29 首位否决、先筛后排、意图分组、深位召回 | 否决、补位、先筛再交 8M 和首屏边界已有对照。区分空上文合理多解、目标在池里但排深、以及目标根本没进入池。 [否决](../tools/phrase_fit/contrast/VETO.md) · [先筛](../tools/phrase_fit/contrast/FILTER_FIRST.md) · [意图](../tools/phrase_fit/contrast/FILTER_INTENT.md) · [首页边界](../tools/phrase_fit/contrast/FILTER_BOUNDARY.md) · [深位](../tools/phrase_fit/contrast/RECALL_INTENT.md) |
| v35–v36 删词监督与风险 | 已有 10,008 条教师标签、第二遍复核、分歧第三遍与共识文件。旧纯标量在严风险预算下常无可用点；冻结 8M 内部特征在那组删词任务中降分。宽松预算下有出手空间的阈值不能照搬为「宁少误滥」。 [Veto Pilot](../tools/phrase_fit/contrast/VETO_PILOT.md) · [标注和校准资产](../target/phrase-veto-v36/) |
| 剪枝的正确项保护 | 已试裸排序分、带弃权的剪枝、LTT、精确 Clopper–Pearson、按键切分及 nightly 外推。0 个金标被剪只能说明保住该批已知目标，其他合理项要独立复核。回看测试集选出的阈值只作诊断。 [剪枝记录](../tools/phrase_fit/contrast/RANK_ABSTENTION.md) |
| 52 页只删不补及删后重排 | 只删不补删 21 项，14 项确认坏、7 项不确定、0 项一致判为应留。两遍既有 LLM A/B 给出 10 页更好、0 页更差。删后另行重排则原页 34 比 6，且损失首位和目标可达性。两者都是已看样本的诊断。 [只删不补](../target/decision-e2e/page-ab/page-vacancy-report.json) · [删后重排](../target/decision-e2e/page-ab/page-rerank-report.json) |
| 位置、校准、复刻与补位 | 已试带排名和位置盲、零伤害校准、独立复刻、组合边界规则、先补半句及不补。复刻中只靠边界的臂未删项。可直接复用冻结协议和回放脚本。 [位置消融协议](../target/decision-e2e/rank-ablation/protocol.json) · [对照](../target/decision-e2e/rank-ablation/report.json) · [复刻](../target/decision-e2e/replication/replication-report.json) · [边界辅助](../target/decision-e2e/boundary-fit-report.json) |
| 候选提名和选择成本 | 扩窗、切词形态、真实路径、深处提名、可补半句、以及选完半句能否继续打完整句均有实验。真实数字键和翻页回放已能测剩余输入和完成成本。 [提名](../tools/phrase_fit/shortlist/README.md) · [切词形态](../tools/phrase_fit/shape_shortlist/README.md) · [前缀](../tools/phrase_fit/contrast/PREFIX_FALLBACK.md) · [空位与补位](../target/decision-e2e/vacancy-report.json) · [真实选择路径](../target/decision-e2e/span-route-report.json) |
| 页面组装及实际屏幕容量 | 有 admission、assembly、offer、qualification 探针和盲评。固定页尺寸与候选条自适应、棋盘是不同口径。旧句级摘要将近似整句推到深处时，P@5、翻页和 KySS 反而变差。 [候选准入](../target/decision-e2e/admission-audit.json) · [页面组装](../target/decision-e2e/assembly-report-public.json) · [前缀提名](../target/decision-e2e/offer-report.json) · [历次界面成本复核](benchmark-reevaluation.md) |

产品目标是删掉明确坏的候选，再按剩余候选的顺序分页。较深的幸存项自然进首页，所以用户已收起独立补位头的研究线。旧短页 A/B 只证明保留旧排序时删垃圾有价值。用答案挑补位的 7/8 胜出是诊断上界，学习出来的补位候选头另有失败对照。 [产品决定的历史记录](../../../.grok/memory-v2/workspaces/lueying-ime-11695cb1/topics/page-length-refill-decision.md) · [诊断上界](../target/decision-e2e/page-ab/page-replacement-report.json) · [补位头迁移实验](../target/decision-e2e/replacement-head-report.json)

候选标注按输入、候选和左文连接。同一拼音与候选在不同左文中可能一个该留、一个该删。旧标签只按拼音和词面合并，确实覆盖过相反标签。修正关联以后做过相同预训练、数据预算和选择流程的 Colab 对照，两版都在旧上下文控制对中没有正确切换。另有原生准入与展示拆分的盲评，已取得分的候选也可能是坏候选。 [上下文训练器](../tools/phrase_fit/contrast/system_one_10m_fit.py) · [匹配对照](../target/decision-e2e/veto-comparison-summary.json) · [准入审查](../target/decision-e2e/admission-review.json) · [展示审查](../target/decision-e2e/assembly-report-public.json)

## 正确候选能否出现

- 学习字母代价解决上游容错。相同 50 句历史 v4 样本只切换代价表时，候选池含答案 34→38，原生停顿首选 30→34。真实 v1–v3 参与代价统计，v4 已用于挑配置。旧报告把字母表、换首开关和模拟路线捆在一起，识别收益先看逐项对照。 [字母代价实验](../target/decision-e2e/EXPERIMENT-LEARNED-CHANNEL.md) · [独立对照记录](../target/decision-e2e/handoff.YfLkKp/)
- 学习代价、二次手误、整串读法保护和换首门槛已有扫描。长句尾延迟和干净输入误改仍需单列。构造噪声只覆盖生成器的错型，历史用户自测不再是新留出。 [替换计划](../target/decision-e2e/REPLACE-PLAN.md) · [条件放开](../target/decision-e2e/GATE-CONDITIONAL.md) · [留出重测](../target/decision-e2e/HELDOUT-RETEST.md)
- 非精确首位的一张同代价提名位也已测过。699 条中只有 11 条能触发，目标进前二从 125 到 126，精确首位样本的提名逐条相同。该结果只能指导相近读音代价的诊断。 [同代价席位](../tools/phrase_fit/contrast/CHANNEL_SLOT.md)
- 词库体积与排序模型体积分开记账。PYD3 已有同词条、保留读音的测量。共用语料有分来源持久缓存和同键数据生成器。排序实验可以复用词库与解码器的路径证据，先检查目标能否通过合法读音或分段选词生成。 [词库现有流程](../../lueying-dict/README.md) · [同键数据生成](../../lueying-dict/scripts/decision_pairs.py) · [词条与频次证据](../../lueying-dict/DICT_MODERN_DEFINITION.md) · [候选路径回放](../tools/phrase_fit/shape_shortlist/PATHS.md)

## 用已有东西接下一轮

1. 先定位错误发生在哪一步。分别统计未入池、进池但未入比选窗口、首选排错、误删和选择成本过高。沿用 pool-dump 的路径字段、prod-order 的停顿及真实选词回放，以及实际候选条成本。
2. 比较模型时锁定词典、搭配、容错和显示方式。记录双模型的实际 Windows 调度和单模型部署时所需的全部权重。逐键同步、停顿首选、真实选择操作和总资产大小分别记录。
3. 按按键、目标、上文及来源核对重叠。已调过的 v4、自测、52 页、上下文 76 句和用过的公开 nightly 都列为已看。分别统计金标目标、其他合理项、评审不确定项及未评项。用开发或校准组选阈值，再看独立验证。
4. 旧题若要重做，记录旧结果、新增机制或新证据、以及什么观察会改变判断。模型训练按用户要求放在 Colab 或 Kaggle，优先 Colab。

## 材料位置

索引覆盖实验记录和代码、主仓提交、target 目录中的可复用产物、兄弟词典仓与工作区旁的决策训练目录。会话补查入口是本机 Pi 的 11 月 29 至 30 日工作区记录、Grok 的「决策模型Colab评测与端到端对比的分布阻塞」及 MiniMax 的替换任务交接。大文件目录按训练清单、实验报告和冻结计划索引，target 链接对应本机缓存。历史 Kaggle 目录留有打包脚本，核验过的这组训练及复现结果来自 Colab。 [Grok 主题记录](../../../.grok/memory-v2/workspaces/lueying-ime-11695cb1/topics/)

| 材料 | 位置 |
|---|---|
| 早期脚本、候选偏好、教师、旧打包及语料 | [拼词首页目录](../tools/phrase_fit/) · [候选偏好与教师](../tools/phrase_fit/contrast/) · [旧打包](../../kit/) · [语料](../../corpus/) |
| 分阶段回放、盲评、交互压力与标题探针 | [端到端实验](../target/decision-e2e/) · [排名消融](../target/decision-e2e/rank-ablation/) · [复刻](../target/decision-e2e/replication/) · [页面 A/B](../target/decision-e2e/page-ab/) |
| 训练、量化、数据及运行脚本 | [决策训练](../../../work/decision-train/) · [同键数据](../../../work/decision-pairs/) · [云端评测](../../../work/decision-eval-kaggle/) · [Kaggle 旧打包](../../../work/decision-kaggle/) |
| Windows 实际交互及性能基准 | [基准设计](benchmark-design.md) · [Windows E2E](../platforms/windows/win-e2e/MEMORY.md) · [数据清单](../tools/bench_data_manifest.json) · [按键选择回放器](../crates/bench/src/prod_order_route.rs) |
