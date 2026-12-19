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

`schema` 的三列为段号、名称、步长，Python 与 Rust 共用。偏移及目录按 SPEC §7.2。词 ID 采用长度、首字、词面排序，目录范围左闭右开。历史 PYD4 的对齐为逐标量一一对应，最多 8 音节。音节编号从 1 起，0 填充。双拼编号按布局名排序，见 vectors.json。conflicts.tsv 仅列已指定的两条双字别名。跨边时连续向同一 ConflictState 输入对齐的标量和音节。默认采用最长可行切分，by_ids 可指定其他切分。调用者在撤权、删除和重建时更换快照号。

Rust parse 只校验结构。可信入口为 release.load，使用调用方固定的公钥验证签名，逐文件校验摘要和代际约束，将同一份不可变字节送入 Rust。Store 为单写者，使用同目录原子替换 CURRENT，保留上一代指针。borrow 在作用域期间保留旧字节。recover 返回完整文件对、仅 base 或空集，空集表示调用方应直通原文。演习密钥仅供当前运行，生产环境不能从待验包读取信任根。

## 放行边界

历史来源的逐批授权未确认，全部隔离。没有引入训练文本，text.tsv 只含表头，channel.tsv 为合成布局向量。没有个人库、真实行为或跨集训练样本。qrich.bin 为实验对照表、不可直接发布。为保持原分值，沿用 BMP 字符编码和 0 空位，非 BMP 在该实验映射到 UNK，保留原词面。行内按 token 重排，短历史按低位最近字编码。神经探针只演习算子、尺度和校准门控。未进行生产重训、搜索评价或真实 Windows 断电测试。
