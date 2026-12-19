# V1 本地候验资产

在工作树根目录运行 `python3 tools/spec_v1_stage2.py <组> <动作>`。每个命令独立重建所需输入，在 `runs/<run-id>/stage2/` 保留报告和证据。需要原仓与研究目录的本地快照、已缓存依赖的 Cargo，以及支持 Ed25519 的 OpenSSL 命令行。Python 仅使用标准库和仓内 PYD4 Reader。

|命令|检查内容|
|---|---|
|facts build / facts audit|每次从原始输入复算 11 个锚点。facts.tsv 保留来源，diff.tsv 的异常位置从 0 起算|
|pack base / readings exhaustive|原始全音与旧键的成员计数、显式分词和默认分词样本、三档扫描及重放|
|pack language / model parity|原实验字节的全部行、弧及抽样回退计分|
|pack release / pack reproduce|签名候验目录、独立重建的两个文件与未签 manifest 字节相等|
|update faults|重签异常、结构损坏、逐段验摘要、断电模拟、代际借用与回滚|

## 读写约定

`schema` 的三列为段号、名称、步长，Python 与 Rust 共用。偏移及目录按 SPEC §7.2。词 ID 采用长度、首字、词面排序，目录范围左闭右开。历史 PYD4 的对齐为逐标量一一对应，最多 8 音节。音节编号从 1 起。双拼编号按布局名排序，见 vectors.json。conflicts.tsv 仅列已指定的两条双字别名。跨边时连续向同一 ConflictState 输入对齐的标量和音节。默认采用最长可行切分，by_ids 可指定其他切分。调用者在撤权、删除和重建时更换快照号。

Rust parse 只校验结构。可信入口为 release.load，使用调用方固定的公钥验证签名，逐文件校验摘要和代际约束，将同一份不可变字节送入 Rust。Store 为单写者，使用同目录原子替换 CURRENT，保留上一代指针。borrow 在作用域期间保留旧字节。recover 返回完整文件对、仅 base 或空集，空集表示调用方应直通原文。演习密钥仅供当前运行，生产环境不能从待验包读取信任根。

## 放行边界

历史来源的逐批授权未确认，全部隔离。没有引入训练文本，text.tsv 只含表头，channel.tsv 为合成布局向量。没有个人库、真实行为或跨集训练样本。qrich.bin 为实验对照表、不可直接发布。为保持原分值，沿用 BMP 字符编码和 0 空位，非 BMP 在该实验映射到 UNK，保留原词面。行内按 token 重排，短历史按低位最近字编码。神经探针只演习算子、尺度和校准门控。未进行生产重训、搜索评价或真实 Windows 断电测试。

## LYB1 1.1 编码

候验包 minimum_reader 为 2，LYM1 仍为 1.0。旧包须整代重建。词面池与 u32 末哨偏移保持原格式。段 5 的每字首个全音作为编码默认值，构建时取历史逐位对齐次数最多的全音，同次数取较小 ID。此顺序不改变反查次序或词音的可靠性。

段 9 每词一字节。0–254 表示唯一一条历史词音的原始先验，各位置音节由默认值恢复。255 表示从段 8 依词 ID 顺序读一组显式记录，包括零条、多音、非默认音、其他来源或先验 255。组头是 u16 条数，每条依次为 u8 来源、u8 先验及与词长相同个数的 u16 音节。加载时校验整段并索引显式组。段 11 仍仅收录逐字全音未覆盖的词 ID。

### 阶段 3 体积对账

与 05409817 同输入构建，按目录 bytes 计，百分比以各自文件总长为分母。608,113 个词形中，16,798 个走显式组。逐词对账覆盖 611,541 条记录的音节、来源、顺序与先验。

|段|1.0 字节|占比|1.1 字节|占比|
|---|---:|---:|---:|---:|
|1 UTF-8 池|5,632,192|24.069%|5,632,192|58.994%|
|2 偏移|2,432,456|10.395%|2,432,456|25.479%|
|3 标量与 token|64,840|0.277%|64,840|0.679%|
|4 音节|3,344|0.014%|3,344|0.035%|
|5 正向|87,448|0.374%|87,448|0.916%|
|6 逆向|87,448|0.374%|87,448|0.916%|
|7 布局|5,539|0.024%|5,539|0.058%|
|8 整词音|12,230,820|52.269%|202,452|2.121%|
|9 词音偏移改为先验与转义|2,432,456|10.395%|608,113|6.370%|
|10 词形段|407,984|1.744%|407,984|4.273%|
|11 例外|592|0.003%|592|0.006%|
|12 冲突|32|<0.001%|32|<0.001%|
|13 双拼键对|10,056|0.043%|10,056|0.105%|
|14 转移|3,976|0.017%|3,976|0.042%|
|头、目录及填充|569|0.002%|576|0.006%|
|合计|23,399,752|100%|9,547,048|100%|

### 本地热回放

将环境变量 `V1_ASSETS` 设为同代候验包目录的绝对路径，单进程运行 `cargo test --offline --locked --release -p lueying-core --lib v1::stage3::hot -- --exact --ignored --nocapture`。Windows GNU 交叉编译时加 `--target x86_64-pc-windows-gnu --no-run`，在 Windows 上将同一组测试参数传给生成的 PE，使用 Windows 路径。轨迹取 eval-clean-extra.tsv 前 32 条合格样本，预热一次，计三轮。单键墙钟只包围开启准入和增量复用的候选器调用。进程 CPU 包含回放开销，RSS 或工作集在末轮结束时读取。此探针不覆盖生产 MSVC、低功耗机或 IPC 到可选的完整 G6 链路。

在 Ryzen 7 5700X 的 WSL2 Linux 上用临时分段计时复核，包含预热的 2,556 键均值如下。各段单独打点，未包含准备、缓存替换和回收等耗时。

|每键均值（ms）|05409817|优化后|
|---|---:|---:|
|构图|0.360|0.081|
|连续性、列扩展与剪枝|2.042|0.348|
|生成动作|0.877|0.033|
|投影与截页|2.053|0.131|

复用列只需保留可续写的精确连通性。统计模型按父状态批量读取后继分数，先排索引，胜出后再复制路径和证据。无校准、无绑定的普通组合可提前排除必然弃权的长终点，保留中间路径与同效果竞争解释。独立反查不走此剪枝。开启校准或关闭准入的测试不能套用上述耗时。

## 阶段 5 本地接线

运行 `python3 tools/spec_v1_stage5.py` 重建临时资产，使用本机 GPU-kit、NumPy、CPU PyTorch 和离线 Cargo。结果在 `/tmp/v1-stage5-smoke/stage5.json`。也可用 `python3 tools/spec_v1.py` 加下列参数单跑。

|参数|范围|
|---|---|
|`bundle compat`|生成冒烟包，核对 4 组黄金向量，检查坏包整档拒绝和统计回退|
|`windows switchover`|启动测试服务进程，检查默认配置、错误摘要、个人词与五槽|
|`windows e2e`|加测安装词表、读音检索、选词、部分写入、私密权限与旧页票据|
|`g6 calibrated-latency`|统计档 Release，按 ABBA 串行回放，每次预热一轮后计八轮。合并同模式的单键样本再取分位数|

A 无校准，B 使用单独的合成 LYC1 压测表，给指定整串桶 10000 条 Good 计数。两者均开启门控。passes 为所有首窗中实际通过长门的项目总数。原始冒烟表不变。压测只测候选器时间，不能用于质量评价。Windows 控件、TSF 写回、读屏、MSVC 设备时延和升级仍需实机记录。

### 配对与训练包

* `punctuation.txt` 中字符串解码后第 i 个标量映射到 0x4dc0+i。保留云端头内的规范字与特殊表摘要，另把标点文件和读音源摘要纳入本地签名清单。`brain_stat::paired` 校验普通同代文件，另允许云端报告固定的两个模型 SHA-256，要求同 token 表和可信 base 清单中的 reading_source。直接挂载不会改写云端文件或赋予发布资格。
* `lyn1.schema` 按 GPU-kit 导出顺序列出张量名、类型和各维长度。Rust 入口为 `NeuralBrain::load_bundle`，可信调用者须固定模型、LYC1 文件、section28 和逻辑校准摘要。失败时返回完整原统计档。冒烟工具在本地生成的文件上计算表摘要，仅做互操作测试。
* 上游 LYN1 只内嵌探针按键、上下文 ID 和预期输出。还需要同次导出的 vocab.json 和前四条开发分片记录。工具将它们转成小端 u16 词表和探针 JSON，Rust 重算全部 36 个整数边分和 12 个质量值。整数逐项相等，浮点绝对误差上限 0.00005。LYC1 二进制只含温度、偏置、桶阈值与计数，统计档按计数平滑，神经档用温度和偏置。JSON 中额外的回归和保序校准未打进 LYC1。

### 测试服务

默认 `Config::Legacy`。仅有文档范围回执的测试宿主可用 `Config::TestV1` 创建一次组合，每次带当前 InputStamp。宿主须提供上一页高水位，切换焦点、权限或资产失信时调用 abort。收到 Resnapshot 必须撤页并重新同步文档，停止当前组合，禁止把未决事件转投旧页。回退时保留删除水位，旧机无法证明水位时关闭个人资料。

独立进程入口 `lueying-server --v1-switchover-test DIR BASE_SHA256 LANGUAGE_SHA256 READINGS_SHA256` 从标准输入读取一段 ASCII 键并返回首窗 JSON。该测试宿主没有文档回执，只能看页，关闭个人资料与学习。退出码 2 表示退旧机，3 表示需重新同步。生产管道默认沿用旧机。

## clean_v1 开发评测

下列命令在仓库根运行。先在有历史源输入的机器上执行第一行，只将生成的 `base.lyb` 和 `seed.json` 与源码同步到语料机的工作目录。示例假设在两端都使用 `runs/dev`，语料机的 `--corpus` 默认为 `/data/workspace/corpus`。同一工作目录可按顺序跑 std 和 lite。

```sh
python3 tools/spec_v1.py pack seed --root runs/dev --clean std
python3 tools/spec_v1.py train calibrate --root runs/dev --clean std
python3 tools/spec_v1.py pack release --root runs/dev --clean std
python3 tools/spec_v1.py pack reproduce --root runs/dev --clean std
python3 tools/spec_v1.py update faults --root runs/dev --clean std
python3 tools/spec_v1.py quality dev --root runs/dev --clean std --reuse
```

`quality dev` 包含重包、复现、故障、加载、质量与热路径回放。省略 `--reuse` 会重新拟合。只在固定开发集上运行，读音由逐字规范音首项生成，整句迁移题使用原键。留出集的 `hold` 不含上下文，最后一列是二字切点，绝不能直接当老引擎的上下文列。将 `hold` 和两档的 `<档名>/{quality-dev,rows}.json` 传到有旧数据的机器后运行

```sh
python3 tools/spec_v1.py quality legacy --root runs/dev --clean std
python3 tools/spec_v1.py quality compare --root runs/dev --clean std
python3 tools/spec_v1.py quality compare --root runs/dev --clean lite
```

`quality legacy` 只需一次。它调用统一模型和决策头生产路径，关闭学习。首页固定五槽。二字路径按实际余串继续，每步选首页最长正确前段，最多 16 次。配对前校验留出切片和行摘要。比较结果在 `paired.json`。没有独立人工标注的开发结果只描述单一目标匹配，无法据此判定 G3 放行。

候验包沿用 LYB1 1.1 和 LYM1 1.0。token 摘要依次覆盖段 3、六个特殊项、60 对小端 u32 标量和槽号，以及 (0xffffffff, 0x4dff) 兜底。旧 LYM 只允许固定 provenance 内的两个文件重封装，重写前核对训练摘要、原始读音源和标点顺序。读音摘要统一到 base 的事实表。新代两文件头一致。可选段 28–32 依次为探针、LYC1、LYN1、词表和四组输入。统计包只带段 29。统计 LYC1 头的四个浮点字段为 [1,2048,0,0]，第二个表示完整动作与不同效果次席的最小分差。仅无左文、方案 0、普通组合的非别名首个完整效果可用。每桶至少 100 个拟合样本，计数按目标命中、未标、未命中写入，未命中全部按风险处理。禁止将这种保守代理解释为人工 Junk。所有候验包都用测试密钥，release_allowed 固定为 false。

GPU-kit 的归档未携带词表与完整探针输入。给出同次导出目录（含 vocab.json 和 dev_calib_shard_0000.npz，需要 NumPy），或在导出机器上用 `tools/spec_v1_stage5.py` 的 `probe_inputs` 生成 vocab.bin 与 probes.json。仅后两个小文件需要随模型移动。使用以下命令，产物目录名加 `-neural`。比较时同样传入 `--bundle`。GPU 校准必须独立证明没有使用留出任务，重叠或无法证明时只作功能回归。

```sh
python3 tools/spec_v1.py quality dev --root runs/dev --clean std --bundle v1_neural_bundle.tar.gz --shards /path/to/matching-export
```

两档都完成后可运行 `python3 tools/spec_v1.py g6 clean --root runs/dev`。它核验各自签名和已测摘要，按 std、lite、lite、std 顺序在独立进程逐键重放，结果写入 clean-abba.json。每次统计热候选器耗时、进程 CPU、末次驻留字节和首页放行长项数。单个混合键桶只作 Linux 开发诊断。

本地迁移题在切片创建时排除与拟合目标同文的条目。两端比较须保留旧引擎回放生成的 P.tsv 和 pages.json。rows.json 各列依次为关门前目标名次、开门后首页目标名次（均从 0 起，未命中为 null）、首页长项数、普通列表长项数、是否找到正确二字切点、是否完成、首页槽数、已估计动作的桶及标签和基点、关门前长项数、是否有首页长整串、实际选择步数。迁移和多音题未标二字切点，忽略接续字段。P 的 pages.json 依次记录首页完整目标名次、长项数、二字文本匹配、实际首切点、是否完成和步数。
