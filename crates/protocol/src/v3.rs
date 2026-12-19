//! v3 线上结构快照。
//!
//! 后续版本的 `Context` 携带双侧正文、锚点与三态隐私,直接改字段会让旧 DLL
//! 的报文无法解码。这里冻结 v3 的请求/应答形状:旧客户端仍按 v3 postcard
//! 编解码,Server 边界把它转换成当前(v5)请求;v3 回复也只写旧客户端认识的字段。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ContextPayload, ContextText, Reply, Request, WirePrivacyState};

/// v3 DLL → Server 请求。字段与 v3 发布时逐项一致。
#[derive(Debug, Serialize, Deserialize)]
pub enum V3Request {
    Hello {
        session: u64,
        host: String,
    },
    Key {
        session: u64,
        key: crate::KeyMsg,
    },
    Sync {
        session: u64,
    },
    Context {
        session: u64,
        text: String,
        #[serde(default)]
        private: bool,
        #[serde(default)]
        fallback: bool,
        #[serde(default)]
        hwnd: u64,
        #[serde(default)]
        epoch: u64,
    },
    SetMode {
        session: u64,
        chinese: bool,
    },
    ToggleMode {
        session: u64,
    },
    ToggleFullwidth {
        session: u64,
    },
    SetFullwidth {
        session: u64,
        fullwidth: bool,
    },
    ReloadConfig,
    TogglePunct,
    ExportUser,
    ImportUser {
        text: String,
    },
    FuzzyStats,
    Status,
    Shutdown,
    Focus {
        session: u64,
        focused: bool,
    },
    CompositionTerminated {
        session: u64,
    },
    Caret {
        session: u64,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    },
    Pick {
        session: u64,
        slot: usize,
    },
    Pin {
        session: u64,
        slot: usize,
    },
    Demote {
        session: u64,
        slot: usize,
    },
    PickIndex {
        session: u64,
        index: usize,
    },
    Finalize {
        session: u64,
    },
    SelectIndex {
        session: u64,
        index: usize,
    },
    Page {
        session: u64,
        delta: i32,
    },
    UiMode {
        session: u64,
        host_draws: bool,
    },
    Expand {
        session: u64,
    },
    SetPageSize {
        session: u64,
        size: usize,
    },
    Ext {
        id: String,
        method: String,
    },
    Goodbye {
        session: u64,
    },
    ScrollTo {
        session: u64,
        offset: usize,
    },
    PinIndex {
        session: u64,
        gidx: usize,
    },
    DemoteIndex {
        session: u64,
        gidx: usize,
    },
}

impl V3Request {
    /// 转成当前(v5)内部请求。v3 只有左文:转换为 `Known(left)` + 右文
    /// `Unknown`;布尔 `private` 映射到三态(v3 没有 `Unknown`)。
    pub fn into_current(self) -> Request {
        match self {
            Self::Hello { session, host } => Request::Hello { session, host },
            Self::Key { session, key } => Request::Key { session, key },
            Self::Sync { session } => Request::Sync { session },
            Self::Context {
                session,
                text,
                private,
                fallback,
                hwnd,
                epoch,
            } => Request::Context {
                session,
                payload: ContextPayload {
                    left: ContextText::Known(text),
                    right: ContextText::Unknown,
                    privacy: WirePrivacyState::from_legacy_private(private),
                    hwnd,
                    epoch,
                    sequence: 0,
                    anchor_revision: 0,
                    fallback_left: fallback,
                    fallback_right: false,
                    // v3 没有选区探测:一律按「未知」的保守值上报。
                    selection_non_empty: false,
                },
            },
            Self::SetMode { session, chinese } => Request::SetMode { session, chinese },
            Self::ToggleMode { session } => Request::ToggleMode { session },
            Self::ToggleFullwidth { session } => Request::ToggleFullwidth { session },
            Self::SetFullwidth { session, fullwidth } => {
                Request::SetFullwidth { session, fullwidth }
            }
            Self::ReloadConfig => Request::ReloadConfig,
            Self::TogglePunct => Request::TogglePunct,
            Self::ExportUser => Request::ExportUser,
            Self::ImportUser { text } => Request::ImportUser { text },
            Self::FuzzyStats => Request::FuzzyStats,
            Self::Status => Request::Status,
            Self::Shutdown => Request::Shutdown,
            Self::Focus { session, focused } => Request::Focus { session, focused },
            Self::CompositionTerminated { session } => Request::CompositionTerminated { session },
            Self::Caret {
                session,
                left,
                top,
                right,
                bottom,
            } => Request::Caret {
                session,
                left,
                top,
                right,
                bottom,
            },
            Self::Pick { session, slot } => Request::Pick { session, slot },
            Self::Pin { session, slot } => Request::Pin { session, slot },
            Self::Demote { session, slot } => Request::Demote { session, slot },
            Self::PickIndex { session, index } => Request::PickIndex { session, index },
            Self::Finalize { session } => Request::Finalize { session },
            Self::SelectIndex { session, index } => Request::SelectIndex { session, index },
            Self::Page { session, delta } => Request::Page { session, delta },
            Self::UiMode {
                session,
                host_draws,
            } => Request::UiMode {
                session,
                host_draws,
            },
            Self::Expand { session } => Request::Expand { session },
            Self::SetPageSize { session, size } => Request::SetPageSize { session, size },
            Self::Ext { id, method } => Request::Ext { id, method },
            Self::Goodbye { session } => Request::Goodbye { session },
            Self::ScrollTo { session, offset } => Request::ScrollTo { session, offset },
            Self::PinIndex { session, gidx } => Request::PinIndex { session, gidx },
            Self::DemoteIndex { session, gidx } => Request::DemoteIndex { session, gidx },
        }
    }
}

/// v3 Server → DLL 应答。字段与 v3 发布时逐项一致。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct V3Reply {
    pub commits: Vec<String>,
    pub preedit: String,
    pub chinese: bool,
    #[serde(default)]
    pub fullwidth: bool,
    pub passthrough: bool,
    #[serde(default)]
    pub groups: Vec<(String, u32)>,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub user_entries: usize,
    #[serde(default)]
    pub status: Option<crate::EngineStatus>,
    #[serde(default)]
    pub candidates: Vec<String>,
    #[serde(default)]
    pub page: usize,
    #[serde(default)]
    pub page_size: usize,
    #[serde(default)]
    pub highlight: usize,
    #[serde(default)]
    pub ext: Option<ExtReply>,
}

/// v3 扩展应答:与 v4 的 [`crate::ExtReply`] 同形,单独复制避免后续字段变化。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtReply {
    pub ok: bool,
    #[serde(default, with = "crate::value_as_json")]
    pub value: Value,
    #[serde(default)]
    pub error: String,
}

impl From<Reply> for V3Reply {
    fn from(reply: Reply) -> Self {
        Self {
            commits: reply.commits,
            preedit: reply.preedit,
            chinese: reply.chinese,
            fullwidth: reply.fullwidth,
            passthrough: reply.passthrough,
            groups: reply.groups,
            user: reply.user,
            user_entries: reply.user_entries,
            status: reply.status,
            candidates: reply.candidates,
            page: reply.page,
            page_size: reply.page_size,
            highlight: reply.highlight,
            ext: reply.ext.map(|ext| ExtReply {
                ok: ext.ok,
                value: ext.value,
                error: ext.error,
            }),
        }
    }
}

impl From<V3Reply> for Reply {
    fn from(reply: V3Reply) -> Self {
        Self {
            commits: reply.commits,
            preedit: reply.preedit,
            chinese: reply.chinese,
            fullwidth: reply.fullwidth,
            passthrough: reply.passthrough,
            groups: reply.groups,
            user: reply.user,
            user_entries: reply.user_entries,
            status: reply.status,
            candidates: reply.candidates,
            page: reply.page,
            page_size: reply.page_size,
            highlight: reply.highlight,
            ext: reply.ext.map(|ext| crate::ExtReply {
                ok: ext.ok,
                value: ext.value,
                error: ext.error,
            }),
            ..Reply::default()
        }
    }
}

impl Request {
    /// 当前请求降级成 v3 报文。`CommitAck` 与带发布版本的 `*At` 语义在
    /// v3 没有对应结构:ACK 返回 `None`,`*At` 退化成不带版本的基础点选。
    ///
    /// v3 只表达左邻正文;右文与三态里的 `Unknown` 无法无损保留。隐私按
    /// 安全规则折叠:只有确认 `Normal` 才写 `private=false`,其余一律受限。
    pub fn downgrade_to_v3(self) -> Option<V3Request> {
        Some(match self {
            Self::Hello { session, host } => V3Request::Hello { session, host },
            Self::Key { session, key } => V3Request::Key { session, key },
            Self::Sync { session } => V3Request::Sync { session },
            Self::Context { session, payload } => V3Request::Context {
                session,
                text: payload.left.text().unwrap_or_default().to_string(),
                private: !matches!(payload.privacy, WirePrivacyState::Normal),
                fallback: payload.fallback_left,
                hwnd: payload.hwnd,
                epoch: payload.epoch,
            },
            Self::SetMode { session, chinese } => V3Request::SetMode { session, chinese },
            Self::ToggleMode { session } => V3Request::ToggleMode { session },
            Self::ToggleFullwidth { session } => V3Request::ToggleFullwidth { session },
            Self::SetFullwidth { session, fullwidth } => {
                V3Request::SetFullwidth { session, fullwidth }
            }
            Self::ReloadConfig => V3Request::ReloadConfig,
            Self::TogglePunct => V3Request::TogglePunct,
            Self::ExportUser => V3Request::ExportUser,
            Self::ImportUser { text } => V3Request::ImportUser { text },
            Self::FuzzyStats => V3Request::FuzzyStats,
            Self::Status => V3Request::Status,
            Self::Shutdown => V3Request::Shutdown,
            Self::Focus { session, focused } => V3Request::Focus { session, focused },
            Self::CompositionTerminated { session } => V3Request::CompositionTerminated { session },
            Self::Caret {
                session,
                left,
                top,
                right,
                bottom,
            } => V3Request::Caret {
                session,
                left,
                top,
                right,
                bottom,
            },
            Self::Pick { session, slot } => V3Request::Pick { session, slot },
            Self::Pin { session, slot } => V3Request::Pin { session, slot },
            Self::Demote { session, slot } => V3Request::Demote { session, slot },
            Self::PickIndex { session, index } => V3Request::PickIndex { session, index },
            Self::Finalize { session } => V3Request::Finalize { session },
            Self::SelectIndex { session, index } => V3Request::SelectIndex { session, index },
            Self::Page { session, delta } => V3Request::Page { session, delta },
            Self::UiMode {
                session,
                host_draws,
            } => V3Request::UiMode {
                session,
                host_draws,
            },
            Self::Expand { session } => V3Request::Expand { session },
            Self::SetPageSize { session, size } => V3Request::SetPageSize { session, size },
            Self::Ext { id, method } => V3Request::Ext { id, method },
            Self::Goodbye { session } => V3Request::Goodbye { session },
            Self::ScrollTo { session, offset } => V3Request::ScrollTo { session, offset },
            Self::PinIndex { session, gidx } => V3Request::PinIndex { session, gidx },
            Self::DemoteIndex { session, gidx } => V3Request::DemoteIndex { session, gidx },
            Self::PickAt {
                session,
                slot,
                publication_revision: _,
            } => V3Request::Pick { session, slot },
            Self::PinAt {
                session,
                slot,
                publication_revision: _,
            } => V3Request::Pin { session, slot },
            Self::DemoteAt {
                session,
                slot,
                publication_revision: _,
            } => V3Request::Demote { session, slot },
            Self::PickIndexAt {
                session,
                index,
                publication_revision: _,
            } => V3Request::PickIndex { session, index },
            Self::PinIndexAt {
                session,
                gidx,
                publication_revision: _,
            } => V3Request::PinIndex { session, gidx },
            Self::DemoteIndexAt {
                session,
                gidx,
                publication_revision: _,
            } => V3Request::DemoteIndex { session, gidx },
            Self::CommitAck(_) | Self::V1 { .. } => return None,
        })
    }
}
