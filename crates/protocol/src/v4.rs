//! v4 线上结构快照。
//!
//! v5 给 `Context` 换了三态隐私、给 `Reply` 加了逐片段元数据、并追加了
//! `CommitAck`。这些都会改变 postcard 的字段布局,不能让已发布的 v4 DLL
//! 跟着改。这里冻结 v4 的请求/应答形状:旧客户端仍按 v4 postcard 编解码,
//! Server 边界把它转换成当前请求;v4 回复也只写旧客户端认识的字段。
//!
//! 字段顺序、类型与 [`crate::v3`] 一样逐项冻结,测试里有发布时的字节快照。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ContextText, KeyMsg, Reply, Request, WirePrivacyState};

/// v4 上下文报文:与 v4 发布时逐项一致(布尔 `private`)。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct V4ContextPayload {
    pub left: ContextText,
    pub right: ContextText,

    pub private: bool,
    pub hwnd: u64,

    pub epoch: u64,
    pub sequence: u64,
    pub anchor_revision: u64,

    pub fallback_left: bool,
    pub fallback_right: bool,
}

/// v4 DLL → Server 请求。字段与 v4 发布时逐项一致。
#[derive(Debug, Serialize, Deserialize)]
pub enum V4Request {
    Hello {
        session: u64,
        host: String,
    },
    Key {
        session: u64,
        key: KeyMsg,
    },
    Sync {
        session: u64,
    },
    Context {
        session: u64,
        payload: V4ContextPayload,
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
    PickAt {
        session: u64,
        slot: usize,
        publication_revision: u64,
    },
    PinAt {
        session: u64,
        slot: usize,
        publication_revision: u64,
    },
    DemoteAt {
        session: u64,
        slot: usize,
        publication_revision: u64,
    },
    PickIndexAt {
        session: u64,
        index: usize,
        publication_revision: u64,
    },
    PinIndexAt {
        session: u64,
        gidx: usize,
        publication_revision: u64,
    },
    DemoteIndexAt {
        session: u64,
        gidx: usize,
        publication_revision: u64,
    },
}

impl From<V4Request> for Request {
    /// v4 只有布尔私密位:`true → Private`、`false → Normal`。
    fn from(request: V4Request) -> Self {
        match request {
            V4Request::Hello { session, host } => Self::Hello { session, host },
            V4Request::Key { session, key } => Self::Key { session, key },
            V4Request::Sync { session } => Self::Sync { session },
            V4Request::Context { session, payload } => Self::Context {
                session,
                payload: crate::ContextPayload {
                    left: payload.left,
                    right: payload.right,
                    privacy: WirePrivacyState::from_legacy_private(payload.private),
                    hwnd: payload.hwnd,
                    epoch: payload.epoch,
                    sequence: payload.sequence,
                    anchor_revision: payload.anchor_revision,
                    fallback_left: payload.fallback_left,
                    fallback_right: payload.fallback_right,
                    // v4 没有选区探测:一律按「未知」的保守值上报。
                    selection_non_empty: false,
                },
            },
            V4Request::SetMode { session, chinese } => Self::SetMode { session, chinese },
            V4Request::ToggleMode { session } => Self::ToggleMode { session },
            V4Request::ToggleFullwidth { session } => Self::ToggleFullwidth { session },
            V4Request::SetFullwidth { session, fullwidth } => {
                Self::SetFullwidth { session, fullwidth }
            }
            V4Request::ReloadConfig => Self::ReloadConfig,
            V4Request::TogglePunct => Self::TogglePunct,
            V4Request::ExportUser => Self::ExportUser,
            V4Request::ImportUser { text } => Self::ImportUser { text },
            V4Request::FuzzyStats => Self::FuzzyStats,
            V4Request::Status => Self::Status,
            V4Request::Shutdown => Self::Shutdown,
            V4Request::Focus { session, focused } => Self::Focus { session, focused },
            V4Request::CompositionTerminated { session } => Self::CompositionTerminated { session },
            V4Request::Caret {
                session,
                left,
                top,
                right,
                bottom,
            } => Self::Caret {
                session,
                left,
                top,
                right,
                bottom,
            },
            V4Request::Pick { session, slot } => Self::Pick { session, slot },
            V4Request::Pin { session, slot } => Self::Pin { session, slot },
            V4Request::Demote { session, slot } => Self::Demote { session, slot },
            V4Request::PickIndex { session, index } => Self::PickIndex { session, index },
            V4Request::Finalize { session } => Self::Finalize { session },
            V4Request::SelectIndex { session, index } => Self::SelectIndex { session, index },
            V4Request::Page { session, delta } => Self::Page { session, delta },
            V4Request::UiMode {
                session,
                host_draws,
            } => Self::UiMode {
                session,
                host_draws,
            },
            V4Request::Expand { session } => Self::Expand { session },
            V4Request::SetPageSize { session, size } => Self::SetPageSize { session, size },
            V4Request::Ext { id, method } => Self::Ext { id, method },
            V4Request::Goodbye { session } => Self::Goodbye { session },
            V4Request::ScrollTo { session, offset } => Self::ScrollTo { session, offset },
            V4Request::PinIndex { session, gidx } => Self::PinIndex { session, gidx },
            V4Request::DemoteIndex { session, gidx } => Self::DemoteIndex { session, gidx },
            V4Request::PickAt {
                session,
                slot,
                publication_revision,
            } => Self::PickAt {
                session,
                slot,
                publication_revision,
            },
            V4Request::PinAt {
                session,
                slot,
                publication_revision,
            } => Self::PinAt {
                session,
                slot,
                publication_revision,
            },
            V4Request::DemoteAt {
                session,
                slot,
                publication_revision,
            } => Self::DemoteAt {
                session,
                slot,
                publication_revision,
            },
            V4Request::PickIndexAt {
                session,
                index,
                publication_revision,
            } => Self::PickIndexAt {
                session,
                index,
                publication_revision,
            },
            V4Request::PinIndexAt {
                session,
                gidx,
                publication_revision,
            } => Self::PinIndexAt {
                session,
                gidx,
                publication_revision,
            },
            V4Request::DemoteIndexAt {
                session,
                gidx,
                publication_revision,
            } => Self::DemoteIndexAt {
                session,
                gidx,
                publication_revision,
            },
        }
    }
}

impl Request {
    /// 当前请求降级成 v4 报文。`CommitAck` 是 v5 新增语义,旧协议没有
    /// 对应结构,返回 `None`,由调用方决定丢弃。
    ///
    /// v5 `Unknown` 在 v4 没有无损表示:按安全规则写成 `private=true`,
    /// 宁可让旧端禁用采集,也不把无法判断的输入范围当成普通字段。
    pub fn downgrade_to_v4(self) -> Option<V4Request> {
        Some(match self {
            Self::Hello { session, host } => V4Request::Hello { session, host },
            Self::Key { session, key } => V4Request::Key { session, key },
            Self::Sync { session } => V4Request::Sync { session },
            Self::Context { session, payload } => V4Request::Context {
                session,
                payload: V4ContextPayload {
                    left: payload.left,
                    right: payload.right,
                    private: !matches!(payload.privacy, WirePrivacyState::Normal),
                    hwnd: payload.hwnd,
                    epoch: payload.epoch,
                    sequence: payload.sequence,
                    anchor_revision: payload.anchor_revision,
                    fallback_left: payload.fallback_left,
                    fallback_right: payload.fallback_right,
                },
            },
            Self::SetMode { session, chinese } => V4Request::SetMode { session, chinese },
            Self::ToggleMode { session } => V4Request::ToggleMode { session },
            Self::ToggleFullwidth { session } => V4Request::ToggleFullwidth { session },
            Self::SetFullwidth { session, fullwidth } => {
                V4Request::SetFullwidth { session, fullwidth }
            }
            Self::ReloadConfig => V4Request::ReloadConfig,
            Self::TogglePunct => V4Request::TogglePunct,
            Self::ExportUser => V4Request::ExportUser,
            Self::ImportUser { text } => V4Request::ImportUser { text },
            Self::FuzzyStats => V4Request::FuzzyStats,
            Self::Status => V4Request::Status,
            Self::Shutdown => V4Request::Shutdown,
            Self::Focus { session, focused } => V4Request::Focus { session, focused },
            Self::CompositionTerminated { session } => V4Request::CompositionTerminated { session },
            Self::Caret {
                session,
                left,
                top,
                right,
                bottom,
            } => V4Request::Caret {
                session,
                left,
                top,
                right,
                bottom,
            },
            Self::Pick { session, slot } => V4Request::Pick { session, slot },
            Self::Pin { session, slot } => V4Request::Pin { session, slot },
            Self::Demote { session, slot } => V4Request::Demote { session, slot },
            Self::PickIndex { session, index } => V4Request::PickIndex { session, index },
            Self::Finalize { session } => V4Request::Finalize { session },
            Self::SelectIndex { session, index } => V4Request::SelectIndex { session, index },
            Self::Page { session, delta } => V4Request::Page { session, delta },
            Self::UiMode {
                session,
                host_draws,
            } => V4Request::UiMode {
                session,
                host_draws,
            },
            Self::Expand { session } => V4Request::Expand { session },
            Self::SetPageSize { session, size } => V4Request::SetPageSize { session, size },
            Self::Ext { id, method } => V4Request::Ext { id, method },
            Self::Goodbye { session } => V4Request::Goodbye { session },
            Self::ScrollTo { session, offset } => V4Request::ScrollTo { session, offset },
            Self::PinIndex { session, gidx } => V4Request::PinIndex { session, gidx },
            Self::DemoteIndex { session, gidx } => V4Request::DemoteIndex { session, gidx },
            Self::PickAt {
                session,
                slot,
                publication_revision,
            } => V4Request::PickAt {
                session,
                slot,
                publication_revision,
            },
            Self::PinAt {
                session,
                slot,
                publication_revision,
            } => V4Request::PinAt {
                session,
                slot,
                publication_revision,
            },
            Self::DemoteAt {
                session,
                slot,
                publication_revision,
            } => V4Request::DemoteAt {
                session,
                slot,
                publication_revision,
            },
            Self::PickIndexAt {
                session,
                index,
                publication_revision,
            } => V4Request::PickIndexAt {
                session,
                index,
                publication_revision,
            },
            Self::PinIndexAt {
                session,
                gidx,
                publication_revision,
            } => V4Request::PinIndexAt {
                session,
                gidx,
                publication_revision,
            },
            Self::DemoteIndexAt {
                session,
                gidx,
                publication_revision,
            } => V4Request::DemoteIndexAt {
                session,
                gidx,
                publication_revision,
            },
            Self::CommitAck(_) | Self::V1 { .. } => return None,
        })
    }
}

/// v4 Server → DLL 应答。字段与 v4 发布时逐项一致。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct V4Reply {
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
    pub publication_revision: u64,
    #[serde(default)]
    pub ext: Option<ExtReply>,
}

/// v4 扩展应答:与当前 [`crate::ExtReply`] 同形,单独复制冻结。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtReply {
    pub ok: bool,
    #[serde(default, with = "crate::value_as_json")]
    pub value: Value,
    #[serde(default)]
    pub error: String,
}

impl From<Reply> for V4Reply {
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
            publication_revision: reply.publication_revision,
            ext: reply.ext.map(|ext| ExtReply {
                ok: ext.ok,
                value: ext.value,
                error: ext.error,
            }),
        }
    }
}

impl From<V4Reply> for Reply {
    fn from(reply: V4Reply) -> Self {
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
            publication_revision: reply.publication_revision,
            ext: reply.ext.map(|ext| crate::ExtReply {
                ok: ext.ok,
                value: ext.value,
                error: ext.error,
            }),
            ..Reply::default()
        }
    }
}
