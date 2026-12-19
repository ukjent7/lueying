# 阶段 0 本地验收

在工作树根目录运行 `python3 tools/spec_v1.py` 加下列子命令。Windows 用 `py -3`。
每次创建独立的 UTC 时间戳和随机后缀目录。verify 和 selftest 读取最近一次对应采集或构建的报告，并记录引用的运行 ID。退出码 0 仅代表本次检查通过，1 表示断言失败，2 表示缺件、未实现或空样本。

- `baseline capture` 保存 P、L、O 目标清单和源码默认值。默认只读相邻主仓 data，按根目录优先、rerank 次之匹配。O 指定单线程代理，实际资产未知。observed 中 null 表示未观测。缺 Windows 运行时跟踪时保持 2。
- `baseline verify` 重算快照并比对 HEAD、工作树状态、配置、文件摘要与三份目标清单。inventory_matches 为真仍可能缺件。已知旧失败仅登记，未在此执行。
- `fixtures build` 写入 fixtures.json。每例有独立 id、gate、event、observations 与布尔期望 expect。event v1 的 instance、seq 标识连接和事件，mode、edit 记录模式与原键编辑，page_ticket、action、cut 表示页、动作与原键字节切点，target、ack、authorization_epoch、timestamp_us 表示目标、写回结果、授权代和微秒时间。
- `gates selftest` 校验夹具完整性，每例判定两遍。G3 单页合成样本使用 Wilson 95% 区间。轨迹数、性能和差值界等均为合成输入。此处未执行真实引擎回放或发行统计验收。
- `split audit` 将每个明文 eval 文件视为一集，含配套 intervals 表，缺左文用空串。按原文二元组聚类，文件内每簇首行以外计重复，跨文件同簇触发 1。clusters.json 记录簇摘要与行号。历史派生关系会造成重合，不能据此推断独立盲集泄漏。

## 阶段 1–3 本地入口

沿用上述脚本和两段式子命令。

- 阶段 1 支持 `action diff`、`session replay`、`session stale`、`session fuzz`、`ack matrix`、`shadow legacy`。
- 阶段 2 的子命令与实验包约束见 [资产说明](../dict/v1/README.md)。
- 阶段 3 用 `python3 tools/spec_v1.py gates run G0 G1 G2 G3 G4`。可指定门的子集。默认读取最近完成的阶段 2 候验包并核对两个文件的摘要，缺包时执行 `pack release`。可用 `--assets runs/<id>/stage2` 指定候验目录。G4 默认 100000 条，可用 `--traces` 指定至少 20000 条。输出在 `runs/<id>/stage3/`。

G0 在三键小表上逐条比对深搜与终点列求解的投影前动作、页及对齐。二者共用信道、Brain 和五槽投影。G1 复核五条输入及添加口语读音前后的首选。G2/G3 成对回放公开集前 32 条合格任务，统计末键普通列表中的长项数、首屏正确二字前段、强制二字后按首屏首个匹配前段继续的完成数。每步使用模拟宿主回执，按已确认左文重解。延迟以微秒为单位，测热态增量解码和投影。G4 为小表随机编辑，另在成对回放中抽查实验包全算。退出 0 只表示本地回归断言成立。报告的 release_verified 恒为 false。

### 候选器调用

从同代不可变字节构建 `channel::Lexicon::load` 和 `brain_stat::StatBrain::load`，用 `solver::CandidateEngine::new` 冻结信道配置和个人视图。全拼为 SchemeId(0)，双拼 1–4 按 mspy、sogou、xiaohe、ziranma 排列。辅码用反引号引入。调用 Solver 时传 None 全算，传可写 Frontier 开启引擎内单组合缓存。撤权或删除时立即 clear 并替换含个人视图的实例。原文单独取 literal_action。其他读音通过 ReadingIndex::enumerate 独立分页。

统计档可装入分桶的 Good、Other、Junk 验证计数，按加一平滑估计概率。实验包未提供已验证桶，普通长项全部弃权。神经模块是有探针的实验骨架，随包没有训练权重。禁止据此宣布 G2/G3 或发布门通过。

## 阶段 5 热候选器对拍

在 WSL 中运行 `python3 tools/spec_v1_stage5.py`。仅复测延迟可运行
`python3 tools/spec_v1_stage5.py g6 calibrated-latency`。检测到 PowerShell 和
wslpath 时，脚本还会用 `LUEYING_NO_UIACCESS=1` 交叉编译
`x86_64-pc-windows-gnu` 测试程序，复制到 Windows 临时目录并通过 WSL 互操作原生执行。
报告写到 `/tmp/v1-stage5-smoke/stage5.json`，双平台验收应同时检查
`linux` 和 `windows-gnu` 两组结果。

A 使用空校准表，B 使用脚本生成的六桶 LYC1 压测表。每个任务清空组合缓存，任务内逐键增量输入。
先在计时外回放 16 轮，每键将首屏长度与完整有序 Action 列表的 Rust Debug 表示取 SHA-256。
每轮 639 个十六进制摘要以换行连接，末尾无换行，再与 74ccb077 同轨迹的摘要比对。
Debug 格式或资产变更会触发差异，需要复核实际动作再更新基线。
计时使用独立进程，预热一轮，再按 ABBA 每段八轮采样。每模式合并 10,224 个原始样本取分位数，
CPU 按进程时间差除以键数，驻留取两段结束时 RSS 或 Windows WorkingSetSize 的较大值。
这里只覆盖统计档热候选器，合成表不能证明线上质量，也不能替代 MSVC 实机发行门。
