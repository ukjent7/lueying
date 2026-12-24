# P3 E1 历史口径（fbc4ec94）

splits.tsv 是 P3 原始无表头 row_id、cluster_id、fold 白名单。只取 v2/v3 dev
保留簇（排除污染、跨折同目标冲突等后的子集）。audit 已消耗，不重切、不再发证。
manifest 的 sources 为临时来源摘要，文件名相对 /tmp/opencode/p3-e1。
不保存旧池、标签、分数或审计正文。

历史池每行 JSON 数组 [id,base,trial|null,state,键长,完整数,短前缀数,lead,有左文,P]。
窗元素 [display,cut字节,reason]。P 元素按序为 display,cut,score,reason,exact,
alias,trusted_long,composed_long,continuable,lexical,音节数,证据来源,margin,
runner,short,lm,whole。runner 为 [下标,可信长,组合长,精确,差异字数]，
lm 为 [low,avg,run,back,weak,depth,gaps,unk,join,first,gain,bos]。
从同次求解合法动作稳定排序按 Effect 去重，仅去掉被拒词典解释降权。
只试放完整无歧义精确非别名 P[0]，无先前拒绝或估计，组合长被 OOD 拦下，
完整竞争者存在、margin 非负且无 UNK。克隆改 Heuristic，要求原页无此效果、
PassLater 进 2–5、首项 Action 与受保护项不变（state=ok）。禁止关门重搜。

A 硬拒。fit 可试放 clause-full 以逐字命中为标签，五折按簇选 logloss。
M 单调分差、B 线性、C 整数树，BL/CL 另用左文增益。冻结结构见 manifest。
仅 cal 拟合 maps，依次为 exact/G/J 的 [斜率,截距]，前二递增、J 递减，
斜率 ridge=1、截距无惩罚、零点正负各半计数。旧盲序按 E1-blind:加行号哈希，
单 AI 仅读文字，G 自然、J 错拼断裂、O 存疑。旧结果仅开发参考。

主指标为 clause-full 完整命中首五，空窗算失，簇内均值再等权。
预测门 .95（伴 .98/.99），Q 点门 G≥.95 且 J≤.01，实测精度另报。
固定网格 .5,.6,.7,.8,.85,.9,.925,.95,.96,.97,.975,.98,.985,.99,.995,.999。
等曝光 10/25/50/100% 向上取整，同分按输入序。唯一分数前缀风险覆盖只作描述。
配对簇 bootstrap 20000 次 seed 31001，95% 区间、双侧精确符号与 Holm，
研究增益至少 3pp 且下界为正。词、混简与受扰层分报。未发证。
