# Night Patrol Automations (Guildmas Stop D)

Two Factory automations form a chain: a nightly repository patrol, followed by a
festive digest of the patrol report.

| Automation | ID | Trigger | What it does |
| --- | --- | --- | --- |
| 掠影夜巡 Night Patrol | `dcf327d8-a729-4df0-a2c8-477830e5ec10` | Schedule `37 2 * * *` (UTC, 02:37 nightly) | Clones this repository, runs a patrol, produces a Markdown report |
| 夜巡读报 Night Bell | `f1510ae8-5f73-4e0e-bd4e-d61cee06a2bc` | Chained: fires when Night Patrol finishes | Reads the patrol report and turns it into a "nice / naughty" night-shift bulletin |

Both run on the Factory Environment `droid-environment`; every run starts on a
fresh machine. The repository is public, so `git clone` needs no credentials.
Both automations are shared with the organization and their run sessions are
visible to the team.

Open them from the Factory App: <https://app.factory.ai/automations>

Latest runs (English output, both succeeded):

| Run | Session |
| --- | --- |
| Night Patrol, manual run 2026-12-08 20:02 UTC | `f0f9c21d-184f-44c7-98e5-53008be42e4a` |
| Night Bell, chained run 2026-12-08 20:04 UTC | `e90b3793-9404-4cab-b9ea-0d5f03045835` |

Session links: <https://app.factory.ai/sessions/f0f9c21d-184f-44c7-98e5-53008be42e4a>
and <https://app.factory.ai/sessions/e90b3793-9404-4cab-b9ea-0d5f03045835>
(visible to organization members).

## What the patrol checks

`lueying` is a Chinese pinyin input method for Windows, written in Rust
(TSF host + Direct2D candidate window). The main crates are `core`, `render`,
`rerank`, `dict`, `ext`, `bench`, `cli`, `protocol`, `win-keys`.

1. **Recent merges** - commits merged into `main` in the last 24 hours.
2. **Benchmark data card self-check** - runs `python3 tools/check_bench_data.py`,
   which verifies that the byte size, SHA-256 and row count of every corpus
   listed in `tools/bench_data_manifest.json` still match the files in the
   repository. A mismatch means the benchmark corpora changed without the data
   card being updated, which is a high-priority finding.
3. **TODO patrol** - greps `crates/` and `platforms/` for `TODO`, `FIXME`,
   `unimplemented!`, `todo!` and `unreachable!()`, grouped by file.
4. **Documentation drift** - checks whether `ARCHITECTURE.md` and `docs/` cover
   every crate that currently exists under `crates/`, and lists the crates that
   no document mentions.

The report always has the same sections: `Night Patrol Summary`, `Recent
Merges`, `Benchmark Data Card Check`, `TODO List`, `Documentation Drift`,
`Recommended Actions`, `Evidence`. The run also writes the same content to
`docs/nightly/nightly-<date>.md` inside the cloned checkout, and prints it as
the final reply of the run.

## Running it on demand

Open "掠影夜巡 Night Patrol" in the Automations page and hit **Run now**; the
chained "夜巡读报 Night Bell" starts on its own afterwards. From a Droid
session you can also ask: `run the automation dcf327d8-a729-4df0-a2c8-477830e5ec10`.

## Reproducing the report locally

```bash
python3 tools/check_bench_data.py
rg -n 'TODO|FIXME|unimplemented!|todo!' crates platforms
git log --since=24.hours --oneline main
```

A report produced this way is checked in at
[`docs/nightly/2026-12-09.en.md`](nightly/2026-12-09.en.md) (Chinese version:
[`docs/nightly/2026-12-09.md`](nightly/2026-12-09.md)).

---

## 中文速览

这是「掠影」仓库的两个 Factory 自动化：每晚 02:37（UTC）定时巡检仓库，产出 Markdown
报告；报告跑完后自动接一条「好孩子 / 淘气孩子」的节日播报。两个自动化均在 Factory
Environment `droid-environment` 上运行，组织内共享。

巡检内容：最近 24 小时合并、基准数据卡自检（`tools/check_bench_data.py`）、TODO 巡逻
（`crates/`、`platforms/`）、文档漂移（`ARCHITECTURE.md` 与 `docs/` 是否覆盖每个 crate）。
中文版报告见 [`docs/nightly/2026-12-09.md`](nightly/2026-12-09.md)。
