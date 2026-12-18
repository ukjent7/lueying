# W3 包 E:L1 + N 双导出与合成自检

本目录是包 E 的训练侧入口:同一份冻结候选池一次导出两套现成训练输入,并把
"跨折零重复 / 特征零错位 / 零泄漏 / 非法来源" 全部做成可重跑的硬断言。

|文件|作用|
|---|---|
|make_fixture.py|生成并校验合成冻结池与白名单(逐字节确定性)|
|fixtures/synthetic_w3_pool.json|合成冻结池:122 帧,含 16 条故意非法的帧|
|fixtures/whitelist_synthetic.json|唯一来源声明(synthetic_edit,upload_allowed=false)|
|validate_export.py|Rust 导出 -> Python 读回 -> 双训练器兼容 -> 硬门自检|

导出器本体是同 crate 的 example: crates/bench/examples/w3_export.rs。

## 一键自检

    RUSTC_WRAPPER="" TMPDIR=/home/kk/.cache/lueying-scratch CARGO_BUILD_JOBS=2 \
    python3 tools/ranking/w3_export/validate_export.py \
      --work-dir /home/kk/.cache/lueying-scratch/w3_export_smoke/selfcheck

输出:

    self-check: NNN 项断言, 0 项失败 -> PASS (.../selfcheck_report.json)

自检条目:

1. 夹具 / 白名单与生成器逐字节一致(含 fixture 的 sha256);
2. Rust 导出成功,manifest 与磁盘产物逐文件核对 bytes + SHA-256;
3. 拒因直方图必须与夹具声明的 expected_rejections 完全相等;
4. L1:八个矩阵的 numpy 读回、组行数、每组唯一 gold、meta 的 ar 列全 NaN、
   100..=144 融合/神经列全 NaN、148 列逐行与冻结池独立重算逐位相等;
5. L1 训练器:train_phase6_gbdt.py --emit fast 跑通,产出的 LYGB 头
   (format/schema/特征数)与 FNV-1a 32 校验和读回一致;
6. N:行字段、task/intent、上下文状态、rivals 去重与上限、截断冲突、
   base_scores 对齐、零 UNK、vocab 等于 train/val 字符集,全部独立重算;
7. N 训练器:train_phase8_bidirectional.py --self-test 通过,EditDataset
   读回条数与张量形状一致;
8. 跨折:用独立 FNV-1a 64 重算 split,group/doc/family/gold/四元/文本键
   两两不相交,holdout 的键与候选文本都不出现在导出里;
9. 来源 fail-closed:个人记忆 / 封存盲测 / replay2 / 未白名单 / sha256 不符 /
   许可证非法 / train_allowed=false / provenance 与白名单不一致,八种全部拒绝,
   只留下 rejected manifest,不写任何训练产物;
10. 检测器自检(负控):故意翻转一列特征、复制一条负例、塞入 holdout 文本、
    篡改一帧 split,四类错误都必须被抓到;
11. 无网络:导出器源码与两个 Python 脚本都不含网络符号/导入,manifest 恒为
    network_upload=false。

## 单独跑导出器

    cargo run -p lueying-bench --example w3_export -- \
      --whitelist tools/ranking/w3_export/fixtures/whitelist_synthetic.json \
      --fixture  tools/ranking/w3_export/fixtures/synthetic_w3_pool.json \
      --out      /home/kk/.cache/lueying-scratch/w3_export_smoke/export \
      --parent-commit "$(git rev-parse HEAD)" \
      --dict data/main.pyd4 --model data/rank-fusion-v1.bin

产物(14 个文件):

    phase6_{train,val}_features.f32   N x 148 小端 f32,Schema v3
    phase6_{train,val}_labels.u8      2 = 精确 gold,0 = 竞争候选
    phase6_{train,val}_groups.u32     每组行数,合计 N
    phase6_{train,val}_meta.f32       N x 2,[base, ar],ar 恒为 NaN
    phase6_summary.json               148 列名 + 特征表指纹 + 计数
    phase8_{train,val}.jsonl.gz       EditDataset 直接可读
    phase8_summary.json               N 侧条数/词表/切分声明
    vocab.json                        train+val 字符集,<pad>/<unk> 起头
    w3_export_index.jsonl             匿名逐帧旁表(组键/doc/family/gold/四元/文本)
    manifest.json                     父提交、来源、许可证、指纹、条数、拒因、SHA-256

## 契约要点

* 只有 manifest 里那份白名单能提供来源;逐路径匹配解析后的绝对路径并核对内容
  sha256,没有"看起来像语料"的宽容分支。
* 分组是连通分量(doc_id / family / near_dup / 同一 gold 短语),切分是
  fnv1a64("lueying-w3-split-v1|<组键>") % 10:0 到 val、1 到 holdout、
  2..=9 到 train;先切分,后造扰动。
* holdout 只进旁表与清单,不进 features/labels/jsonl/vocab。
* L1 只写推理可见证据;100..=144 的融合/神经列保持 NaN,绝不写 0。
* N 的 rivals 最多 15 条、截断后去重、多字 gold 至少钉一条多字整串竞争者;
  base_scores 与 [gold] + rivals 同长同序,缺分写 null;没有折外教师就不写
  ar_scores/minicpm_scores。
* 本工具没有网络代码,也不接受上传开关。
