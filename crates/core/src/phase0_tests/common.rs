//! Phase 0 专项回归:测试词典、真实资产加载与追踪辅助。

use std::path::Path;
use std::sync::Arc;

use crate::{Config, Engine, Key, Script, features};
use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;

/// 冻结的小词典:字数、词频与生产主词典同量级,让排序差异可复现。
pub(crate) const DICT: &str = "\
把\t1119162\tba
吧\t2767395\tba
爸\t29935\tba
八\t29935\tba
拔\t19711\tba
巴\t10532\tba
不是\t1585314\tbu'shi
问题\t973653\twen'ti
不要\t500000\tbu'yao
错的\t10000\tcuo'de
差\t100\tcha
推广平台\t100\ttui'guang'ping'tai
你\t10000\tni
等\t1000000\tdeng
扽\t1\tden
和\t6382704\the
喝\t259274\the
参\t6468\tcan
惨\t29935\tcan
有\t5552848\tyou
又\t1585314\tyou
我们\t2767395\two'men
我\t16921046\two
门\t100000\tmen
走\t500000\tzou
今天\t500000\tjin'tian
天气\t500000\ttian'qi
很\t5000000\then
不错\t1000000\tbu'cuo
明天\t300000\tming'tian
薅羊毛\t1134\thao'yang'mao
真的\t973653\tzhen'de
真的好\t45462\tzhen'de'hao
好爽\t920\thao'shuang
豪爽\t801\thao'shuang
爽\t9163\tshuang
这个\t1478669\tzhe'ge
人\t5000000\tren
操作\t300000\tcao'zuo
这样\t500000\tzhe'yang
玩\t100000\twan
得\t5000000\tde
怎么\t1286418\tzen'me
怎么办\t159238\tzen'me'ban
办\t100000\tban
不\t1000000\tbu
这么\t500000\tzhe'me
肿么办\t5249\tzhong'me'ban
桌面版\t650\tzhuo'mian'ban
公式\t13915\tgong'shi
公示\t26043\tgong'shi
共识\t17148\tgong'shi
工事\t32094\tgong'shi
攻势\t5249\tgong'shi
工时\t3224\tgong'shi
公司\t973653\tgong'si
攻事\t500\tgong'si
人工\t500000\tren'gong
智能\t500000\tzhi'neng
发展\t300000\tfa'zhan
";

pub(crate) fn dict() -> Arc<Dictionary> {
    let (dict, errors) = Dictionary::from_text(DICT);
    assert_eq!(errors, 0, "测试词典不应有坏行");
    Arc::new(dict)
}

/// 默认测试引擎:内置模块(英文、短语、联想、简繁)+ 5 条摘要窗口;打开追踪。
pub(crate) fn engine() -> Engine {
    let mut engine = Engine::new(dict(), Config::default())
        .with_modules(Arc::new(features::builtins(Script::Simplified)));
    engine.enable_trace();
    engine
}

pub(crate) fn type_into(engine: &mut Engine, raw: &str) {
    for ch in raw.chars() {
        let events = engine.process(Key::Letter(ch));
        assert!(events.is_empty(), "{ch}: {events:?}");
    }
}

pub(crate) fn type_in(engine: &mut Engine, context: &str, raw: &str) {
    engine.set_context(context);
    type_into(engine, raw);
}

/// 生产资产。仓库不提交 `data/`,没有资产时测试明确跳过。
pub(crate) fn real_assets() -> Option<(Arc<Dictionary>, Arc<Gram>)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dict_path = root.join("data/main.pyd4");
    let gram_path = root.join("data/collocation.bin");
    if !dict_path.is_file() || !gram_path.is_file() {
        eprintln!("skip: 生产资产不在 {:?}", root.join("data"));
        return None;
    }
    let (dict, errors) = Dictionary::from_path(&dict_path).ok()?;
    if errors != 0 {
        eprintln!("skip: 主词典有 {errors} 条坏记录");
        return None;
    }
    let gram = Gram::open(&gram_path).ok()?;
    Some((Arc::new(dict), Arc::new(gram)))
}

pub(crate) fn real_engine(dict: &Arc<Dictionary>, gram: &Arc<Gram>, context: &str) -> Engine {
    let mut engine = Engine::new(Arc::clone(dict), Config::default())
        .with_gram(Arc::clone(gram))
        .with_modules(Arc::new(features::builtins(Script::Simplified)));
    engine.enable_trace();
    engine.set_context(context);
    engine
}

pub(crate) fn rank_of(engine: &Engine, text: &str) -> Option<usize> {
    engine
        .candidates_detailed()
        .iter()
        .position(|c| c.text == text)
}
