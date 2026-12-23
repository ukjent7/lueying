//! 扩展命令查询与执行。
use super::*;
/// `Ext` 的 `commands.list`:标题表就是已加载命令的权威清单,供外部
/// 启动器枚举(PowerToys 命令面板书签、脚本、CLI `lueying ext commands`)。
pub(crate) fn commands_list(state: &State) -> Result<serde_json::Value, String> {
    let mut list = state.ext.titles();
    list.sort();
    Ok(serde_json::Value::Array(
        list.into_iter()
            .map(|(id, title)| serde_json::json!({ "id": id, "title": title }))
            .collect(),
    ))
}

/// `Ext` 的 `command.run`:外部启动器触发扩展命令。与动作候选、热键走
/// 同一条执行路径,结果落在掠影自己的界面与日志;执行是异步的,这里只
/// 确认已投递。隐私字段下拒绝,与热键的门禁一致。
pub(crate) fn command_run(state: &State, id: &str) -> Result<serde_json::Value, String> {
    if state
        .active_published()
        .is_some_and(|published| published.private)
    {
        return Err("隐私字段下不执行扩展命令".into());
    }
    // 清单 id 一律小写;外部调用方大小写混用也认。
    let id = id.trim().to_ascii_lowercase();
    if !state.ext.titles().iter().any(|(known, _)| known == &id) {
        return Err(format!("命令 {id} 不存在;用 commands.list 查看可用命令"));
    }
    state.ext.invoke(&id, "外部触发");
    Ok(serde_json::json!({ "submitted": true, "command": id }))
}
