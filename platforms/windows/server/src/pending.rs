//! 候选窗点选/翻页产生的待写回应答。
//!
//! 点选把上屏文本排进会话的待写回队列,TSF 下一次 `Sync` 取走。这条路径
//! 与按键应答共用一份装配逻辑:中文/全角位与内联文本必须跟 `commits`
//! 一起带走,否则全角开关会在取走的应答里丢掉;队列只保留一条,同一批
//! 上屏文本取走一次就清空,不会在下一次轮询里重复上屏。

use lueying_core::Event;
use lueying_protocol::{Reply, SessionView};

/// 事件里的上屏文本,保持发生顺序。
pub fn commits_of(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Commit(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// 把一次点选的 `commits` 排进待写回队列,并同步模式位与内联文本。
///
/// 队列里已有上屏文本时只往后追加:两次点选在同一次 `Sync` 之前到达,
/// 两段文字都会上屏,顺序与发生顺序一致。没有 `commits` 时不建空应答。
pub fn queue_commits(pending: &mut Option<Reply>, events: &[Event], view: &SessionView) {
    if !events.iter().any(|event| matches!(event, Event::Commit(_))) {
        return;
    }
    let reply = pending.get_or_insert_with(|| Reply {
        chinese: view.chinese,
        fullwidth: view.fullwidth,
        ..Reply::default()
    });
    reply
        .commits
        .extend(events.iter().filter_map(|event| match event {
            Event::Commit(text) => Some(text.clone()),
            _ => None,
        }));
    reply.preedit.clone_from(&view.preedit);
    reply.chinese = view.chinese;
    reply.fullwidth = view.fullwidth;
}

/// 取走待写回的应答;没有就是空。取走后队列为空,下一次轮询不会再上屏。
pub fn take(pending: &mut Option<Reply>) -> Option<Reply> {
    pending.take()
}

/// 内联文本与模式位跟上当前视图;已经取到的上屏文本保持不变。
pub fn sync(pending: &mut Option<Reply>, view: &SessionView) {
    if let Some(reply) = pending.as_mut() {
        reply.preedit.clone_from(&view.preedit);
        reply.chinese = view.chinese;
        reply.fullwidth = view.fullwidth;
    }
}

/// 后台重排落地后,把在途应答里的候选与内联文本同步到当前引擎状态。
/// 按键应答在重排完成前就已生成,不同步的话 TSF 会写回旧顺序。
pub fn sync_page(pending: &mut Option<Reply>, view: &SessionView) {
    if let Some(reply) = pending.as_mut() {
        reply.preedit.clone_from(&view.preedit);
        reply.chinese = view.chinese;
        reply.fullwidth = view.fullwidth;
        reply.candidates.clone_from(&view.candidates);
        reply.page = view.page;
        reply.page_size = view.page_size;
        reply.highlight = view.highlight;
    }
}

/// 把队列里的上屏文本并进本次应答:先队列、后本次,顺序与发生顺序一致。
pub fn merge(reply: &mut Reply, carried: Option<Reply>) {
    if let Some(mut carried) = carried {
        carried.commits.append(&mut reply.commits);
        reply.commits = carried.commits;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lueying_core::session;
    use lueying_core::{Config, Engine, Key};
    use lueying_dict::Dictionary;

    use super::*;

    fn composed(keys: &str) -> Engine {
        let mut engine = Engine::new(Arc::new(Dictionary::builtin()), Config::default());
        for key in keys.chars() {
            engine.process(Key::Letter(key));
        }
        engine
    }

    fn view_of(engine: &Engine) -> SessionView {
        let mut view = SessionView::default();
        session::refresh(engine, &mut view);
        view
    }

    fn fullwidth_view() -> SessionView {
        SessionView {
            preedit: "hao".into(),
            chinese: false,
            fullwidth: true,
            ..SessionView::default()
        }
    }

    #[test]
    fn a_grid_pick_queues_its_commit_once_and_later_polls_see_nothing() {
        let mut engine = composed("nihao");
        assert!(
            engine.candidates_detailed().len() > 1,
            "展开棋盘至少要有两格候选"
        );
        // 棋盘点选按全局序号走 `pick`,不是固定条的 `pick_in_page`。
        let index = 1;
        let picked = engine.candidates_detailed()[index].text.clone();
        let events = engine.pick(index);
        // 生产路径先 refresh_view,再排队。
        let view = view_of(&engine);
        let mut pending = None;
        queue_commits(&mut pending, &events, &view);
        let reply = take(&mut pending).expect("点选上屏必须进待写回队列");
        assert_eq!(reply.commits, vec![picked]);
        assert!(reply.preedit.is_empty(), "上屏后没有内联文本");
        assert!(
            take(&mut pending).is_none(),
            "取走后就清空:下一次 Sync 不能重复上屏"
        );
    }

    #[test]
    fn strip_and_grid_picks_queue_the_same_text() {
        // `a231360f` 的镜像:两条点选路径必须把同一段文字排进同一条队列。
        let mut strip = composed("nihao");
        let mut grid = composed("nihao");
        let strip_events = strip.pick_in_page(0);
        let grid_events = grid.pick(0);
        let mut pending = None;
        queue_commits(&mut pending, &strip_events, &view_of(&strip));
        let from_strip = take(&mut pending).expect("固定条点选待写回");
        queue_commits(&mut pending, &grid_events, &view_of(&grid));
        let from_grid = take(&mut pending).expect("棋盘点选待写回");
        assert_eq!(from_strip.commits, from_grid.commits);
        assert!(take(&mut pending).is_none());
    }

    #[test]
    fn a_pick_without_commits_does_not_build_an_empty_reply() {
        let events = [Event::Passthrough(Key::Esc)];
        let mut pending = None;
        queue_commits(&mut pending, &events, &fullwidth_view());
        assert!(pending.is_none());
    }

    #[test]
    fn queued_commits_keep_their_order_and_accumulate_across_picks() {
        let view = fullwidth_view();
        let mut pending = None;
        queue_commits(&mut pending, &commits(&["甲", "乙"]), &view);
        // 第二次点选抢在同一次 Sync 之前:接着往后排,不覆盖。
        queue_commits(&mut pending, &commits(&["丙"]), &view);
        let reply = take(&mut pending).expect("待写回");
        assert_eq!(reply.commits, ["甲", "乙", "丙"]);
    }

    #[test]
    fn a_queued_pick_keeps_the_mode_bits_and_preedit_beside_the_commits() {
        // 队列可能已经被别的路径留成 `Reply::default()`(两个位都是 false)。
        let mut pending = Some(Reply::default());
        queue_commits(&mut pending, &commits(&["你好"]), &fullwidth_view());
        let reply = take(&mut pending).expect("待写回");
        assert_eq!(reply.commits, ["你好"]);
        assert_eq!(reply.preedit, "hao", "内联文本跟着提交一起带走");
        assert!(!reply.chinese, "中文位不能丢");
        assert!(reply.fullwidth, "全角位不能丢");
    }

    #[test]
    fn sync_updates_the_bits_without_touching_queued_commits() {
        let mut pending = None;
        queue_commits(&mut pending, &commits(&["你好"]), &fullwidth_view());
        let view = SessionView {
            preedit: String::new(),
            chinese: true,
            fullwidth: false,
            candidates: vec!["你".into(), "尼".into()],
            page: 2,
            page_size: 5,
            highlight: 3,
            ..SessionView::default()
        };
        sync(&mut pending, &view);
        let reply = pending.as_ref().expect("待写回");
        assert_eq!(reply.commits, ["你好"], "sync 只同步模式位与内联文本");
        assert!(reply.preedit.is_empty());
        assert!(reply.chinese);
        assert!(!reply.fullwidth);
        assert!(reply.candidates.is_empty());

        sync_page(&mut pending, &view);
        let reply = pending.as_ref().expect("待写回");
        assert_eq!(reply.commits, ["你好"]);
        assert_eq!(reply.candidates, ["你", "尼"]);
        assert_eq!((reply.page, reply.page_size, reply.highlight), (2, 5, 3));
    }

    #[test]
    fn merging_puts_queued_commits_before_this_replys_own() {
        let mut reply = Reply {
            commits: vec!["本次".into()],
            ..Reply::default()
        };
        let carried = Reply {
            commits: vec!["点选".into()],
            ..Reply::default()
        };
        merge(&mut reply, Some(carried));
        assert_eq!(reply.commits, ["点选", "本次"]);
        // 没有待写回内容时原样不动。
        merge(&mut reply, None);
        assert_eq!(reply.commits, ["点选", "本次"]);
    }

    fn commits(texts: &[&str]) -> Vec<Event> {
        texts
            .iter()
            .map(|text| Event::Commit((*text).to_string()))
            .collect()
    }
}
