# 夜巡自动化（Guildmas Stop D）

> English version: [nightly-patrol.en.md](nightly-patrol.en.md)

本仓库接入了两个 Factory 自动化，组成一条链：定时巡检 → 节日化播报。

| 自动化 | ID | 触发 | 作用 |
| --- | --- | --- | --- |
| 掠影夜巡 Night Patrol | `dcf327d8-a729-4df0-a2c8-477830e5ec10` | 计划任务 `37 2 * * *`（UTC，每晚 02:37） | 克隆本仓库做一次巡检，产出中文 Markdown 报告 |
| 夜巡读报 Night Bell | `f1510ae8-5f73-4e0e-bd4e-d61cee06a2bc` | 上一个自动化跑完后自动接续 | 把巡检报告读成「好孩子 / 淘气孩子」播报与值班便条 |

两个自动化都跑在 Factory Environment `droid-environment` 上，每次运行起一台干净的机器，
仓库是公开的，`git clone` 不需要凭据。两者都是组织内共享（Shared），运行 session 对团队可见。

在 Factory App 的 Automations 页面可以打开这两个自动化，看到每次运行的结果与 session 链接：
<https://app.factory.ai/automations>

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

在 Factory App 的 Automations 页面打开「掠影夜巡 Night Patrol」，点 **Run now**；
链式的「夜巡读报 Night Bell」会在它结束后自动接上。

终端里也可以直接对 ID 点火：

```
# 在 Droid 会话里说：run the automation dcf327d8-a729-4df0-a2c8-477830e5ec10
```

## 本地复现报告

除了让自动化跑，下面几步在本地就能得到同样的结论：

```bash
python3 tools/check_bench_data.py
rg -n 'TODO|FIXME|unimplemented!|todo!' crates platforms
git log --since=24.hours --oneline main
```
