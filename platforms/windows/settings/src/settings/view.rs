//! 设置窗的页面模型:左栏分类导航,右栏设置卡片,点控件改配置。
//!
//! 这一层不碰 Windows:页面长什么样、点一下改哪个配置、Tab 走到哪,都在
//! 这里;平台侧只管窗口、绘制与文件对话框。Linux E2E 因此能直接断言
//! 设置页的结构与交互结果。

use lueying_ext::manifest::metrics::ExtMetrics;
use lueying_protocol::EngineStatus;

use crate::settings::ext;
use crate::settings::model::Id;
use crate::settings::schema::ControlDef;
use lueying_server::config::AppConfig;

pub use crate::settings::schema::PageId;

pub use crate::settings::consent::{ConsentState, ScriptEntry};

/// 控件 id 的前缀。分段组用「前缀 + 格下标」,其余控件用「前缀 + 0」。
pub mod ids {
    pub const UPDATE: &str = "update";
    pub const SCHEME: &str = "scheme";
    pub const AUX: &str = "aux";
    pub const CHINESE_PUNCT: &str = "chinese-punct";
    pub const SHIFT_TOGGLE: &str = "shift-toggle";
    pub const TYPING_LOG: &str = "typing-log";
    pub const TYPING_OPEN: &str = "typing-open";
    pub const TYPING_CLEAR: &str = "typing-clear";
    pub const TRADITIONAL: &str = "traditional";
    pub const REGION: &str = "region";
    pub const PAGE_SIZE: &str = "page-size";
    pub const TOOLBAR_SCALE: &str = "toolbar-scale";
    pub const LAYOUT: &str = "layout";
    pub const MATERIAL: &str = "material";
    pub const FROST: &str = "glass-frost";
    pub const CANDIDATE_WIDTH: &str = "candidate-width";
    pub const CANDIDATE_SCALE: &str = "candidate-scale";
    pub const ACCENT: &str = "accent";
    pub const SCRIPTS: &str = "scripts";
    pub const SCRIPTS_DIR: &str = "scripts-dir";
    pub const IMPORT_LUEXT: &str = "ext-import";
    pub const CONSENT: &str = "consent";
    pub const EXT_METRICS: &str = "ext-metrics";
    pub const EXT_STORE: &str = "ext-store";
    pub const EXT_INSTALLED: &str = "ext-installed";
    pub const OCR: &str = "ocr";
    pub const OCR_DIR: &str = "ocr-dir";
    pub const PHRASES: &str = "phrases";
    pub const PUNCT: &str = "punct";
    pub const APPS: &str = "apps";
    pub const APPS_ADD: &str = "apps-add";
    /// 按应用列表最多渲染多少行。
    pub const APP_SLOTS: usize = 16;
    pub const BACKUP_EXPORT: &str = "backup-export";
    pub const BACKUP_IMPORT: &str = "backup-import";
    pub const IMPORT_USER: &str = "import-user";
    pub const EXPORT_USER: &str = "export-user";
    pub const DIAGNOSTICS: &str = "diagnostics";
    pub const CHANNEL: &str = "channel";
    pub const CLOSE: &str = "close";
    pub const SAVE: &str = "save";
    /// 已安装扩展列表最多渲染多少项。
    pub const SCRIPT_SLOTS: usize = 16;

    /// 第 `slot` 个已安装扩展的启用开关前缀。
    pub fn script_toggle(slot: usize) -> &'static str {
        match slot {
            0 => "script-0",
            1 => "script-1",
            2 => "script-2",
            3 => "script-3",
            4 => "script-4",
            5 => "script-5",
            6 => "script-6",
            7 => "script-7",
            8 => "script-8",
            9 => "script-9",
            10 => "script-10",
            11 => "script-11",
            12 => "script-12",
            13 => "script-13",
            14 => "script-14",
            15 => "script-15",
            _ => "script-0",
        }
    }

    /// 启用开关前缀 → 已安装列表下标。
    pub fn script_slot(base: &str) -> Option<usize> {
        let slot: usize = base.strip_prefix("script-")?.parse().ok()?;
        (slot < SCRIPT_SLOTS).then_some(slot)
    }

    /// 按应用列表第 `slot` 行的标点按钮前缀。
    pub fn app_punct(slot: usize) -> &'static str {
        const IDS: [&str; APP_SLOTS] = [
            "app-punct-0",
            "app-punct-1",
            "app-punct-2",
            "app-punct-3",
            "app-punct-4",
            "app-punct-5",
            "app-punct-6",
            "app-punct-7",
            "app-punct-8",
            "app-punct-9",
            "app-punct-10",
            "app-punct-11",
            "app-punct-12",
            "app-punct-13",
            "app-punct-14",
            "app-punct-15",
        ];
        IDS.get(slot).copied().unwrap_or(IDS[0])
    }

    /// 标点按钮前缀 → 按应用列表下标。
    pub fn app_punct_slot(base: &str) -> Option<usize> {
        let slot: usize = base.strip_prefix("app-punct-")?.parse().ok()?;
        (slot < APP_SLOTS).then_some(slot)
    }

    /// 按应用列表第 `slot` 行的学习按钮前缀。
    pub fn app_learning(slot: usize) -> &'static str {
        const IDS: [&str; APP_SLOTS] = [
            "app-learning-0",
            "app-learning-1",
            "app-learning-2",
            "app-learning-3",
            "app-learning-4",
            "app-learning-5",
            "app-learning-6",
            "app-learning-7",
            "app-learning-8",
            "app-learning-9",
            "app-learning-10",
            "app-learning-11",
            "app-learning-12",
            "app-learning-13",
            "app-learning-14",
            "app-learning-15",
        ];
        IDS.get(slot).copied().unwrap_or(IDS[0])
    }

    /// 学习按钮前缀 → 按应用列表下标。
    pub fn app_learning_slot(base: &str) -> Option<usize> {
        let slot: usize = base.strip_prefix("app-learning-")?.parse().ok()?;
        (slot < APP_SLOTS).then_some(slot)
    }

    const EXT_FIELD_PREFIX: &str = "ext:";

    /// 清单的扩展 id 与设置键都不含 `:`，两者一起标识卡片上的控件。
    pub fn ext_field(id: &str, key: &str) -> String {
        format!("{EXT_FIELD_PREFIX}{id}:{key}")
    }

    pub(crate) fn ext_field_parts(base: &str) -> Option<(&str, &str)> {
        base.strip_prefix(EXT_FIELD_PREFIX)?.split_once(':')
    }
}

/// 提示的种类:决定页脚那行字是什么颜色。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Notice {
    None,
    Info,
    Success,
    Error,
}

/// 更新状态:设置窗只关心按钮上写什么、能不能点。
#[derive(Clone, Debug)]
pub enum UpdateState {
    /// 还没查过。
    Idle,
    Checking,
    Latest,
    NoRelease,
    /// 有新版可装,版本号在这里。
    Available(String),
    /// 正在下载安装包;版本号用于按钮文案,按钮同时禁用防重复点击。
    Installing(String),
    Failed(String),
}

/// 按应用开关的三态循环:跟随全局 → 开 → 关 → 跟随全局。
fn cycle_override(current: Option<bool>) -> Option<bool> {
    match current {
        None => Some(true),
        Some(true) => Some(false),
        Some(false) => None,
    }
}

/// 页面里要用的颜色,由平台侧按主题算好传进来。
#[derive(Clone, Debug, Default)]
pub struct PageColors {
    /// 普通提示文字的颜色。
    pub notice_info: u32,
    /// 成功提示的颜色。
    pub notice_success: u32,
    /// 失败提示的颜色。
    pub notice_error: u32,
    /// 主题色分段里每一格的颜色,顺序同 `lueying_server::accents::ACCENTS`。
    pub accents: Vec<u32>,
}

/// 平台侧要去做的事:改配置之外的动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Save,
    Close,
    CheckUpdate,
    InstallUpdate(String),
    ChooseScript,
    OpenScripts,
    OpenTypingLog,
    ClearTypingLog,
    ImportLuext,
    ApproveExtension,
    RefreshExtMetrics,
    OpenExtension(String),
    OpenOcrModels,
    /// 编辑扩展密钥:扩展 id、设置键、显示标题。
    EditSecret(String, String, String),
    OpenPhrases,
    OpenPunct,
    OpenApps,
    /// 从正在运行的程序里挑一个加入按应用配置。
    AddApp,
    BackupExport,
    BackupImport,
    ImportUser,
    ExportUser,
    Diagnostics,
}

/// 设置窗的状态:配置 + 服务端回来的东西 + 提示。
pub struct Settings {
    pub cfg: AppConfig,
    /// 读入或最近一次存盘时的版本;存盘只写相对它改动的项,
    /// 服务端在此期间改的项(如 Ctrl+. 切换标点)因此保留。
    pub saved: AppConfig,
    /// 配置文件路径;没有就存不了。
    pub path: Option<std::path::PathBuf>,
    /// 模糊组当前适应次数,来自常驻 Server。
    pub groups: Vec<(String, u32)>,
    /// 引擎资源状态;服务未运行时是 None。
    pub status: Option<EngineStatus>,
    /// 后台正在读取引擎状态;首屏与刷新期间不把 None 说成服务未运行。
    pub status_loading: bool,
    /// 后台查询失败的原因，如服务无响应或正忙。
    pub status_error: Option<String>,
    /// 模糊组查询失败时单独展示，避免误报为零组。
    pub groups_error: Option<String>,
    /// 页脚那行提示文字。
    pub message: String,
    pub notice: Notice,
    /// 安装目录里的版本号。
    pub current: String,
    pub updates: UpdateState,
    /// 可安装的发布元数据;Available/Installing 时存在。
    pub release: Option<crate::update::Release>,
    /// 更新检查的代际号;切渠道或重新检查时递增,过期回调按它丢弃。
    pub update_generation: u64,
    /// 已安装的运行期扩展包;平台侧读目录后填入。
    pub scripts: Vec<ScriptEntry>,
    /// PP-OCRv6 模型是否齐全;平台侧检查目录后填入。
    pub ppocr_ready: bool,
    /// 服务端写下的扩展运行指标;服务未运行时是 None。
    pub ext_metrics: Option<ExtMetrics>,
    /// 左栏当前打开的页面。
    pub page: PageId,
    /// 顶部搜索框的文字;非空时右栏显示跨页搜索结果。
    pub search: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            cfg: AppConfig::default(),
            saved: AppConfig::default(),
            path: None,
            groups: Vec::new(),
            status: None,
            status_loading: false,
            groups_error: None,
            status_error: None,
            message: String::new(),
            notice: Notice::None,
            current: String::new(),
            updates: UpdateState::Idle,
            release: None,
            update_generation: 0,
            scripts: Vec::new(),
            ppocr_ready: false,
            ext_metrics: None,
            page: PageId::Input,
            search: String::new(),
        }
    }
}

mod pages;

impl Settings {
    fn full_only(&self, base: &str) -> bool {
        let id = lueying_server::shuangpin::ID;
        base == ids::SCHEME
            && !(self.cfg.extensions.iter().any(|entry| entry == id)
                && self
                    .scripts
                    .iter()
                    .any(|script| script.id == id && script.consent == ConsentState::Approved))
    }

    /// 换掉配置。
    pub fn with_config(cfg: AppConfig) -> Self {
        Self {
            saved: cfg.clone(),
            cfg,
            ..Self::default()
        }
    }

    /// 清掉提示与清空确认态。
    pub fn clear_notice(&mut self) {
        self.notice = Notice::None;
        self.message.clear();
    }

    /// 记一条提示。
    pub fn say(&mut self, notice: Notice, message: impl Into<String>) {
        self.notice = notice;
        self.message = message.into();
    }

    /// 选择运行期扩展;`None` 关闭。下标越界按关闭处理。
    pub fn select_script(&mut self, index: Option<usize>) {
        match index.and_then(|index| self.scripts.get(index)) {
            Some(script) => self.cfg.extensions = vec![script.id.clone()],
            None => self.cfg.extensions.clear(),
        }
        self.clear_notice();
    }

    /// 启用 `id` 前停用同类扩展;返回被停用扩展的名字,给提示用。
    fn displace_same_category(&mut self, id: &str) -> Vec<String> {
        let Some(category) = self
            .scripts
            .iter()
            .find(|script| script.id == id)
            .and_then(|script| script.category)
        else {
            return Vec::new();
        };
        let mut displaced = Vec::new();
        let scripts = &self.scripts;
        self.cfg.extensions.retain(|enabled| {
            let same = enabled != id
                && scripts
                    .iter()
                    .any(|script| &script.id == enabled && script.category == Some(category));
            if same {
                let name = scripts
                    .iter()
                    .find(|script| &script.id == enabled)
                    .map_or_else(|| enabled.clone(), |script| script.name.clone());
                displaced.push(name);
            }
            !same
        });
        displaced
    }

    /// 点一下控件:能改配置的直接改,改不了的交给平台侧。
    pub fn activate(&mut self, id: &Id) -> Option<Action> {
        if let Some(page) = PageId::from_nav(&id.base) {
            self.page = page;
            self.search.clear();
            self.clear_notice();
            return None;
        }
        if let Some(slot) = ids::script_slot(&id.base) {
            let script_id = self.scripts.get(slot)?.id.clone();
            let enabled = self.cfg.extensions.contains(&script_id);
            self.set_extension_enabled(&script_id, !enabled);
            return None;
        }
        if let Some(slot) = ids::app_punct_slot(&id.base) {
            if let Some(host) = self.cfg.apps.keys().nth(slot).cloned() {
                let current = self.cfg.apps[&host].punct;
                if let Some(over) = self.cfg.apps.get_mut(&host) {
                    over.punct = cycle_override(current);
                }
                self.clear_notice();
            }
            return None;
        }
        if let Some(slot) = ids::app_learning_slot(&id.base) {
            if let Some(host) = self.cfg.apps.keys().nth(slot).cloned() {
                let current = self.cfg.apps[&host].learning;
                if let Some(over) = self.cfg.apps.get_mut(&host) {
                    over.learning = cycle_override(current);
                }
                self.clear_notice();
            }
            return None;
        }
        if let Some(def) = crate::settings::schema::find(&id.base) {
            let Some(ui) = &def.ui else {
                return None;
            };
            let mut channel_changed = false;
            match &ui.control {
                ControlDef::Toggle { get, set, .. } => {
                    let next = !get(&self.cfg);
                    set(&mut self.cfg, next);
                }
                ControlDef::Segment { choices, set, .. } => {
                    if id.index < choices.len() && (id.index == 0 || !self.full_only(&id.base)) {
                        let previous = self.cfg.update_channel;
                        set(&mut self.cfg, id.index);
                        channel_changed =
                            def.key == "update_channel" && self.cfg.update_channel != previous;
                    }
                }
                ControlDef::Slider { .. } => {}
            }
            if channel_changed {
                // 用户自己在界面上选过渠道,后续不再被「预发布版默认走测试」覆盖。
                self.cfg.update_channel_explicit = true;
                // 旧渠道的版本信息和在途检查都属于别的渠道,立即作废。
                self.reset_updates();
                self.say(Notice::Info, "已切换更新渠道,点「检查更新」按新渠道检查");
            } else {
                self.clear_notice();
            }
            return None;
        }
        if let Some(field) = ext::Field::find(&self.scripts, &id.base) {
            if field.setting.is_secret() {
                return Some(Action::EditSecret(
                    field.script.id.clone(),
                    field.setting.key.clone(),
                    field.setting.title.clone(),
                ));
            }
            if field.apply(&mut self.cfg, id.index) {
                self.clear_notice();
            }
            return None;
        }
        match id.base.as_str() {
            ids::EXT_STORE => crate::ext_store::OFFICIAL
                .get(id.index)
                .map(|entry| Action::OpenExtension(entry.id.to_string())),
            ids::EXT_INSTALLED => self
                .scripts
                .get(id.index)
                .map(|entry| Action::OpenExtension(entry.id.clone())),
            ids::OCR_DIR => Some(Action::OpenOcrModels),
            ids::UPDATE => match &self.updates {
                UpdateState::Checking | UpdateState::Installing(_) => None,
                UpdateState::Available(version) if self.release.is_some() => {
                    Some(Action::InstallUpdate(version.clone()))
                }
                _ => Some(Action::CheckUpdate),
            },
            ids::SCRIPTS => Some(Action::ChooseScript),
            ids::SCRIPTS_DIR => Some(Action::OpenScripts),
            ids::TYPING_OPEN => Some(Action::OpenTypingLog),
            ids::TYPING_CLEAR => Some(Action::ClearTypingLog),
            ids::IMPORT_LUEXT => Some(Action::ImportLuext),
            ids::CONSENT => Some(Action::ApproveExtension),
            ids::EXT_METRICS => Some(Action::RefreshExtMetrics),
            ids::PHRASES => Some(Action::OpenPhrases),
            ids::PUNCT => Some(Action::OpenPunct),
            ids::APPS => Some(Action::OpenApps),
            ids::APPS_ADD => Some(Action::AddApp),
            ids::BACKUP_EXPORT => Some(Action::BackupExport),
            ids::BACKUP_IMPORT => Some(Action::BackupImport),
            ids::IMPORT_USER => Some(Action::ImportUser),
            ids::EXPORT_USER => Some(Action::ExportUser),
            ids::DIAGNOSTICS => Some(Action::Diagnostics),
            ids::CLOSE => Some(Action::Close),
            ids::SAVE => Some(Action::Save),
            _ => None,
        }
    }

    pub(crate) fn set_extension_enabled(&mut self, id: &str, enabled: bool) {
        if !self.scripts.iter().any(|script| script.id == id) {
            return;
        }
        if !enabled {
            self.cfg.extensions.retain(|candidate| candidate != id);
            self.clear_notice();
        } else if !self.cfg.extensions.iter().any(|candidate| candidate == id) {
            let displaced = self.displace_same_category(id);
            self.cfg.extensions.push(id.to_string());
            self.clear_notice();
            if !displaced.is_empty() {
                self.say(
                    Notice::Info,
                    format!("已停用同类扩展:{}", displaced.join("、")),
                );
            }
        }
    }

    /// 左右键改分段组的值;返回有没有改成。
    pub fn shift(&mut self, id: &Id, delta: isize) -> bool {
        if let Some(def) = crate::settings::schema::find(&id.base) {
            let Some(ui) = &def.ui else {
                return false;
            };
            let ControlDef::Segment { choices, .. } = &ui.control else {
                return false;
            };
            if choices.is_empty() || self.full_only(&id.base) {
                return false;
            }
            let current = self.selected(&id.base);
            let next = (current as isize + delta).rem_euclid(choices.len() as isize) as usize;
            self.activate(&Id::new(id.base.clone(), next));
            return true;
        }
        if let Some(field) = ext::Field::find(&self.scripts, &id.base) {
            let count = field.setting.options().len();
            if count == 0 {
                return false;
            }
            let next =
                (field.selected(&self.cfg) as isize + delta).rem_euclid(count as isize) as usize;
            field.apply(&mut self.cfg, next);
            self.clear_notice();
            return true;
        }
        false
    }

    /// 滑杆的连续值;滑杆拖动走这条,不走 activate。
    pub fn set_slider(&mut self, base: &str, value: f32) -> bool {
        let Some(def) = crate::settings::schema::find(base) else {
            return false;
        };
        let Some(ui) = def.ui.as_ref() else {
            return false;
        };
        match &ui.control {
            ControlDef::Slider { set, .. } => {
                set(&mut self.cfg, value);
                self.clear_notice();
                true
            }
            _ => false,
        }
    }

    /// 滑杆当前值;没有这个控件时回 0。
    pub fn slider_value(&self, base: &str) -> f32 {
        crate::settings::schema::find(base)
            .and_then(|def| def.ui.as_ref())
            .and_then(|ui| match &ui.control {
                ControlDef::Slider { get, .. } => Some(get(&self.cfg)),
                _ => None,
            })
            .unwrap_or(0.0)
    }

    /// 这个前缀是否可走左右键切换;扩展字段的实际类型由 `shift` 查清单。
    pub fn is_segment(base: &str) -> bool {
        crate::settings::schema::find(base).is_some_and(|def| {
            def.ui
                .as_ref()
                .is_some_and(|ui| matches!(&ui.control, ControlDef::Segment { .. }))
        }) || ids::ext_field_parts(base).is_some()
    }

    /// 分段组当前选中的是第几格。
    pub fn selected(&self, base: &str) -> usize {
        if self.full_only(base) {
            return 0;
        }
        if let Some(ui) = crate::settings::schema::find(base).and_then(|def| def.ui.as_ref()) {
            match &ui.control {
                ControlDef::Toggle { get, .. } => return usize::from(get(&self.cfg)),
                ControlDef::Segment { get, .. } => return get(&self.cfg),
                ControlDef::Slider { .. } => return 0,
            }
        }
        ext::Field::find(&self.scripts, base).map_or(0, |field| field.selected(&self.cfg))
    }

    /// 切到左栏的某一页;搜索状态随之清空。
    pub fn set_page(&mut self, page: PageId) {
        self.page = page;
        self.search.clear();
    }

    /// 更新顶部搜索词;空串恢复当前页。
    pub fn set_search(&mut self, text: impl Into<String>) {
        self.search = text.into();
        self.clear_notice();
    }

    /// 搜索是否处于激活状态。
    pub fn searching(&self) -> bool {
        !self.search.trim().is_empty()
    }
}

pub use crate::settings::text::status_detail;

#[cfg(test)]
mod tests;
