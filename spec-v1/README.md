# 阶段 0 本地验收

在工作树根目录运行 `python3 tools/spec_v1.py` 加下列子命令。Windows 用 `py -3`。
每次创建独立的 UTC 时间戳和随机后缀目录。verify 和 selftest 读取最近一次对应采集或构建的报告，并记录引用的运行 ID。退出码 0 仅代表本次检查通过，1 表示断言失败，2 表示缺件、未实现或空样本。

- `baseline capture` 保存 P、L、O 目标清单和源码默认值。默认只读相邻主仓 data，按根目录优先、rerank 次之匹配。O 指定单线程代理，实际资产未知。observed 中 null 表示未观测。缺 Windows 运行时跟踪时保持 2。
- `baseline verify` 重算快照并比对 HEAD、工作树状态、配置、文件摘要与三份目标清单。inventory_matches 为真仍可能缺件。已知旧失败仅登记，未在此执行。
- `fixtures build` 写入 fixtures.json。每例有独立 id、gate、event、observations 与布尔期望 expect。event v1 的 instance、seq 标识连接和事件，mode、edit 记录模式与原键编辑，page_ticket、action、cut 表示页、动作与原键字节切点，target、ack、authorization_epoch、timestamp_us 表示目标、写回结果、授权代和微秒时间。
- `gates selftest` 校验夹具完整性，每例判定两遍。G3 单页合成样本使用 Wilson 95% 区间。轨迹数、性能和差值界等均为合成输入。此处未执行真实引擎回放或发行统计验收。
- `split audit` 将每个明文 eval 文件视为一集，含配套 intervals 表，缺左文用空串。按原文二元组聚类，文件内每簇首行以外计重复，跨文件同簇触发 1。clusters.json 记录簇摘要与行号。历史派生关系会造成重合，不能据此推断独立盲集泄漏。
