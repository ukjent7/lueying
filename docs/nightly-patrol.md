# 夜巡自动化（Guildmas Stop D）

本仓库接入了两个 Factory 自动化，组成一条链：定时巡检 → 节日化播报。

| 自动化 | ID | 触发 | 作用 |
| --- | --- | --- | --- |
| 掠影夜巡 Night Patrol | `44f3ff75-0589-46e4-9ffc-c51115f25253` | 计划任务 `37 2 * * *`（每晚 02:37） | 克隆本仓库做一次巡检，产出中文 Markdown 报告 |
| 夜巡读报 Night Bell | `7c1e4691-aa1b-4f32-8286-3c9410e6a63f` | 上一个自动化跑完后自动接续 | 把巡检报告读成「好孩子 / 淘气孩子」播报与值班便条 |

两个自动化都跑在 Factory Environment `droid-environment` 上，每次运行起一台干净的机器，
仓库是公开的，`git clone` 不需要凭据。

## 夜巡做什么

1. **近期变更**：最近 24 小时合并到 `main` 的提交。
2. **基准数据卡自检**：跑 `python3 tools/check_bench_data.py`，校验
   `tools/bench_data_manifest.json` 里登记的语料大小/哈希与仓库中的实际文件是否一致。
   不一致说明基准数据被改动却没有更新数据卡，属高优先级。
3. **待办巡逻**：在 `crates/` 与 `platforms/` 的 Rust 源码里搜 `TODO`、`FIXME`、
   `unimplemented!`、`todo!`、`unreachable!()`，按文件归类。
4. **文档漂移**：核对 `ARCHITECTURE.md` 与 `docs/` 是否覆盖 `crates/` 下现存的每个 crate。

报告章节固定为：`🔔 夜巡摘要`、`近期合并`、`基准数据卡自检`、`待办清单`、`文档漂移`、
`建议动作`、`证据`。最后一步会把同一份内容写进运行机器上的
`docs/nightly/nightly-<日期>.md`，并作为该次运行的最终回复正文输出。

## 手工触发

```bash
# 在 Factory 终端里对自动化执行一次
droid automations run "掠影夜巡 Night Patrol"
```

也可以在 Factory App 的 Automations 页面点 Run。

## 本地复现报告

除了让自动化跑，下面几步在本地就能得到同样的结论：

```bash
python3 tools/check_bench_data.py
rg -n 'TODO|FIXME|unimplemented!|todo!' crates platforms
git log --since=24.hours --oneline main
```
