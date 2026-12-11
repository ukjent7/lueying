//! 掠影 Wasm 扩展的 Rust SDK(WASI 0.3 组件 ABI)。
//!
//! 扩展作者实现 [`Extension`],用 `export_component!` 声明命令;产物是
//! 标准 WebAssembly 组件,宿主按 WIT 契约 `lueying:ext@2.0.0` 类型化调用:
//! 命令收参数 JSON 回结果 JSON,外观收场景 JSON 回补丁 JSON。命令与服务
//! 都是同步调用,宿主在扩展自己的 worker 上阻塞等待。
//!
//! 宿主服务走 WIT 导入(编译期检查);清单 `needs` 里没声明的服务在
//! 调用时被宿主拒绝。服务失败直接是 `Err`;宿主也盯着这条:扩展吞掉服务错误仍
//! 返回成功,宿主照样把这次调用判失败,失败不会被静默放过。
//!
//! 打包:先编 `wasm32-unknown-unknown`,再用 `wasm-tools component new`
//! 包成组件放进扩展目录。非 Wasm 目标(宿主侧测试)上的服务调用是返回
//! `Err` 的桩,方便在普通 `cargo test` 里检查作者逻辑。

#![deny(missing_docs)]

pub use crate::proto::{
    AsrText, AudioRecording, ClipboardHistory, ClipboardHistoryItem, ClipboardText, Delivered,
    FETCH_DEFAULT_LIMIT, FETCH_DEFAULT_TIMEOUT_MS, FetchArgs, FetchResult, OcrText, PanelResult,
    SCENE_API, SceneIn, ScenePatch, SelectedText, Shot, StoreKeys, StoreValue,
};

/// 扩展入口。
///
/// 宿主只调用清单里声明过的命令;`appearance` 只在清单 `appearance: true`
/// 时被派发。实现类型必须能放进静态 `Mutex`,也就是 `Send`。
pub trait Extension: Send + Default {
    /// 初始化;返回 `Err` 会让扩展加载失败。
    fn init(&mut self) -> Result<(), String> {
        Ok(())
    }

    /// 执行一条命令;参数与返回值都是 JSON 文本。
    fn command(&mut self, id: &str, _args: &str) -> Result<String, String> {
        Err(format!("扩展没有命令 {id}"))
    }

    /// 返回一帧外观补丁;`Ok(None)` 表示这一帧不改。
    fn appearance(&mut self, _scene: &SceneIn) -> Result<Option<ScenePatch>, String> {
        Ok(None)
    }
}

/// 生成 WIT record → proto record 的逐字段转换函数。
///
/// 只在 wasm32 目标生成;宿主侧测试不需要这些函数。
#[macro_export]
#[doc(hidden)]
macro_rules! __lueying_conv {
    ($( fn $name:ident($from:ty) -> $to:ident { $($field:ident),* $(,)? } )*) => {
        $(
            #[cfg(target_arch = "wasm32")]
            fn $name(v: $from) -> $crate::guest::$to {
                $crate::guest::$to { $($field: v.$field),* }
            }
        )*
    };
}

/// 生成作者面的服务外观函数:host 上一律返回「没有宿主服务」。
#[macro_export]
#[doc(hidden)]
macro_rules! __lueying_guest_fn {
    ($(#[$meta:meta])* $name:ident ( $( $arg:ident : $ty:ty ),* $(,)? ) -> $ret:ident = $call:expr => $conv:ident ; $($rest:tt)*) => {
        $(#[$meta])*
        pub fn $name($($arg: $ty),*) -> ::std::result::Result<$crate::guest::$ret, ::std::string::String> {
            #[cfg(target_arch = "wasm32")]
            {
                ::std::result::Result::Ok($conv($call?))
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                ::std::result::Result::Err(::std::string::String::from("非 wasm 目标没有宿主服务"))
            }
        }
        $crate::__lueying_guest_fn!($($rest)*);
    };
    ($(#[$meta:meta])* $name:ident ( $( $arg:ident : $ty:ty ),* $(,)? ) -> () = $call:expr ; $($rest:tt)*) => {
        $(#[$meta])*
        pub fn $name($($arg: $ty),*) -> ::std::result::Result<(), ::std::string::String> {
            #[cfg(target_arch = "wasm32")]
            {
                $call?;
                ::std::result::Result::Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                ::std::result::Result::Err(::std::string::String::from("非 wasm 目标没有宿主服务"))
            }
        }
        $crate::__lueying_guest_fn!($($rest)*);
    };
    () => {};
}

/// 组件 ABI 的扩展导出(WASI 0.3 Component Model)。
///
/// 用法:`lueying_ext::export_component!(MyExt, commands: [show])`。
/// 产物是标准 WebAssembly 组件,服务调用走 WIT 类型化接口(编译期检查);
/// 服务失败直接是 `Err`。作者 crate 需要依赖 `wit-bindgen` 与
/// `serde_json`(生成的绑定与外观引用它们)。
#[macro_export]
#[doc(hidden)]
macro_rules! __lueying_export_component {
    ($ty:ty, $wit:literal) => {
        // 非 wasm 目标:保活作者扩展类型与其 Extension 实现,宿主侧单测可
        // 直接驱动逻辑(静态 Mutex 探针保活)。
        #[cfg(not(target_arch = "wasm32"))]
        const _: () = {
            static __LUEYING_EXTENSION: ::std::sync::Mutex<::std::option::Option<$ty>> =
                ::std::sync::Mutex::new(::std::option::Option::None);
            #[allow(dead_code)]
            fn __lueying_probe() {
                let mut guard = __LUEYING_EXTENSION.lock().unwrap();
                guard.get_or_insert_with(<$ty as ::std::default::Default>::default);
            }
        };

        // 生成导入与导出;契约按相对路径取(第一方扩展与宿主同仓)。
        #[cfg(target_arch = "wasm32")]
        ::wit_bindgen::generate!({
            path: $wit,
            world: "extension",
        });

        #[cfg(target_arch = "wasm32")]
        static __LUEYING_EXTENSION: ::std::sync::Mutex<::std::option::Option<$ty>> =
            ::std::sync::Mutex::new(::std::option::Option::None);

        // —— 生成 record ↔ proto record,字段逐一对位 ——
        $crate::__lueying_conv! {
            fn __lueying_conv_shot(lueying::ext::capture::ShotResult) -> Shot {
                file, width, height
            }
            fn __lueying_conv_ocr(lueying::ext::ocr::RecognizeResult) -> OcrText {
                text, lang
            }
            fn __lueying_conv_deliver(lueying::ext::output::DeliverResult) -> Delivered {
                delivered
            }
            fn __lueying_conv_panel(lueying::ext::panel::ShowResult) -> PanelResult {
                selected
            }
            fn __lueying_conv_clipboard_text(lueying::ext::clipboard::ReadResult) -> ClipboardText {
                text
            }
            fn __lueying_conv_audio(lueying::ext::audio::RecordResult) -> AudioRecording {
                file, seconds
            }
            fn __lueying_conv_asr(lueying::ext::asr::RecognizeResult) -> AsrText {
                text
            }
            fn __lueying_conv_store_value(lueying::ext::store::GetResult) -> StoreValue {
                value
            }
            fn __lueying_conv_store_keys(lueying::ext::store::ListResult) -> StoreKeys {
                keys
            }
            fn __lueying_conv_fetch(lueying::ext::network::FetchResult) -> FetchResult {
                status, body
            }
            fn __lueying_conv_selected(lueying::ext::context::SelectionResult) -> SelectedText {
                text
            }
        }

        // 列表项要逐项转换,单独手写。
        #[cfg(target_arch = "wasm32")]
        fn __lueying_conv_clipboard_history(
            v: lueying::ext::clipboard::HistoryResult,
        ) -> $crate::guest::ClipboardHistory {
            $crate::guest::ClipboardHistory {
                items: v.items.into_iter().map(|item| $crate::guest::ClipboardHistoryItem {
                    text: item.text,
                    time: item.time,
                    tag: item.tag,
                }).collect(),
            }
        }

        // —— 导出面:init / command / appearance,委托给作者扩展 ——
        #[cfg(target_arch = "wasm32")]
        struct __LueyingEntry;

        #[cfg(target_arch = "wasm32")]
        impl exports::entry::Guest for __LueyingEntry {
            fn init() -> ::std::result::Result<(), ::std::string::String> {
                let mut slot = __LUEYING_EXTENSION.lock().unwrap();
                if slot.is_some() {
                    return Ok(());
                }
                *slot = Some(<$ty as ::std::default::Default>::default());
                match slot.as_mut().unwrap().init() {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        *slot = ::std::option::Option::None;
                        Err(error)
                    }
                }
            }

            fn command(
                id: ::std::string::String,
                args: ::std::string::String,
            ) -> ::std::result::Result<::std::string::String, ::std::string::String> {
                let mut slot = __LUEYING_EXTENSION.lock().unwrap();
                let extension = slot
                    .as_mut()
                    .ok_or_else(|| ::std::string::String::from("扩展未初始化"))?;
                extension.command(&id, &args)
            }

            fn appearance(
                scene_json: ::std::string::String,
            ) -> ::std::result::Result<
                ::std::option::Option<::std::string::String>,
                ::std::string::String,
            > {
                let scene: $crate::guest::SceneIn = ::serde_json::from_str(&scene_json)
                    .map_err(|error| format!("场景解析失败: {error}"))?;
                let mut slot = __LUEYING_EXTENSION.lock().unwrap();
                let extension = slot
                    .as_mut()
                    .ok_or_else(|| ::std::string::String::from("扩展未初始化"))?;
                match extension.appearance(&scene)? {
                    Some(patch) => {
                        let json = ::serde_json::to_string(&patch)
                            .map_err(|error| format!("外观补丁序列化失败: {error}"))?;
                        Ok(Some(json))
                    }
                    None => Ok(None),
                }
            }
        }

        #[cfg(target_arch = "wasm32")]
        export!(__LueyingEntry);

        // —— 作者面的服务外观:签名与 v1 相同,作者代码零改动 ——
        $crate::__lueying_guest_fn! {
            capture_shot() -> Shot =
                lueying::ext::capture::shot(lueying::ext::capture::ShotOptions { region: None })
                => __lueying_conv_shot;
            ocr_recognize(file: &str, lang: Option<&str>) -> OcrText =
                lueying::ext::ocr::recognize(&lueying::ext::ocr::RecognizeOptions {
                    file: file.to_string(),
                    lang: lang.map(str::to_string),
                    engine: None,
                }) => __lueying_conv_ocr;
            output_deliver(text: &str) -> Delivered =
                lueying::ext::output::deliver(&lueying::ext::output::DeliverOptions {
                    text: text.to_string(),
                }) => __lueying_conv_deliver;
            panel_show(title: &str, items: &[::std::string::String]) -> PanelResult =
                lueying::ext::panel::show(&lueying::ext::panel::ShowOptions {
                    title: title.to_string(),
                    items: items.to_vec(),
                }) => __lueying_conv_panel;
            clipboard_read() -> ClipboardText =
                lueying::ext::clipboard::read() => __lueying_conv_clipboard_text;
            clipboard_write(text: &str) -> () =
                lueying::ext::clipboard::write(&lueying::ext::clipboard::WriteOptions {
                    text: text.to_string(),
                });
            clipboard_history(limit: usize) -> ClipboardHistory =
                lueying::ext::clipboard::history(lueying::ext::clipboard::HistoryOptions {
                    limit: Some(limit as u32),
                }) => __lueying_conv_clipboard_history;
            clipboard_remember(text: &str, tag: &str) -> () =
                lueying::ext::clipboard::remember(&lueying::ext::clipboard::RememberOptions {
                    text: text.to_string(),
                    tag: Some(tag.to_string()),
                });
            clipboard_history_clear() -> () = lueying::ext::clipboard::clear();
            audio_record(seconds: u32) -> AudioRecording =
                lueying::ext::audio::record(lueying::ext::audio::RecordOptions {
                    seconds: Some(seconds),
                }) => __lueying_conv_audio;
            asr_recognize(file: &str) -> AsrText =
                lueying::ext::asr::recognize(&lueying::ext::asr::RecognizeOptions {
                    file: file.to_string(),
                }) => __lueying_conv_asr;
            store_get(key: &str) -> StoreValue =
                lueying::ext::store::get(&lueying::ext::store::GetOptions {
                    key: key.to_string(),
                }) => __lueying_conv_store_value;
            store_set(key: &str, value: &str) -> () =
                lueying::ext::store::set(&lueying::ext::store::SetOptions {
                    key: key.to_string(),
                    value: value.to_string(),
                });
            store_remove(key: &str) -> () =
                lueying::ext::store::remove(&lueying::ext::store::RemoveOptions {
                    key: key.to_string(),
                });
            store_list() -> StoreKeys = lueying::ext::store::list() => __lueying_conv_store_keys;
            network_fetch(options: &$crate::guest::FetchArgs) -> FetchResult =
                lueying::ext::network::fetch(&lueying::ext::network::FetchOptions {
                    url: options.url.clone(),
                    method: options.method.clone(),
                    headers: options.headers.clone(),
                    body: options.body.clone(),
                    limit: options.limit,
                    timeout_ms: options.timeout_ms,
                }) => __lueying_conv_fetch;
            context_selection() -> SelectedText =
                lueying::ext::context::selection() => __lueying_conv_selected;
            notify_show(title: &str, body: &str) -> () =
                lueying::ext::notify::show(&lueying::ext::notify::ShowOptions {
                    title: title.to_string(),
                    body: body.to_string(),
                });
            hotkey_register(id: &str, modifiers: &[&str], key: &str) -> () =
                lueying::ext::hotkey::register(&lueying::ext::hotkey::RegisterOptions {
                    id: id.to_string(),
                    modifiers: modifiers.iter().map(|m| m.to_string()).collect(),
                    key: key.to_string(),
                });
            hotkey_unregister(id: &str) -> () =
                lueying::ext::hotkey::unregister(&lueying::ext::hotkey::UnregisterOptions {
                    id: id.to_string(),
                });
            hotkey_press(id: &str) -> () =
                lueying::ext::hotkey::press(&lueying::ext::hotkey::PressOptions {
                    id: id.to_string(),
                });
        }

    };
}

/// 组件 ABI 的扩展导出:分发到内部实现。
///
/// 第一方扩展(在 `extensions/<id>/` 下)直接用默认契约路径;仓外或深层
/// 目录的 crate 用 `wit:` 给出相对本 crate 的 `lueying.wit` 路径。
#[macro_export]
macro_rules! export_component {
    ($ty:ty, wit: $wit:literal $(, commands: [$($command:ident),* $(,)?])? $(,)?) => {
        // 展开体是另一层宏调用,末尾的分号让它成为合法的 item。
        $crate::__lueying_export_component!($ty, $wit);
    };
    ($ty:ty $(, commands: [$($command:ident),* $(,)?])? $(,)?) => {
        $crate::__lueying_export_component!($ty, "../../crates/ext/lueying.wit");
    };
}
