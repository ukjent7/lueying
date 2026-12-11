//! 更新检查与安装的状态机。不碰 Windows,Linux 单测直接驱动同一条路径。
//!
//! 每个后台检查带一个代际号:切渠道、重新检查或清空状态都会递增它,
//! 迟到的异步结果拿旧代际回来时直接丢弃,不会覆盖新渠道的状态。

use lueying_protocol::version;
use lueying_server::config::Channel as ConfigChannel;

use crate::settings::view::{Notice, Settings, UpdateState};
use crate::update::{Channel, Check, Release};

impl Settings {
    /// 未显式选择渠道时,预发布版默认走测试渠道。
    ///
    /// 只改内存里的默认值,连 `saved` 一起改,避免刚启动就显示「有未保存修改」;
    /// 用户明确写进 `config.toml` 的渠道不会被覆盖。
    pub(crate) fn apply_channel_default(&mut self, current: &str) -> bool {
        if self.cfg.update_channel_explicit || !version::is_prerelease(current) {
            return false;
        }
        let changed = self.cfg.update_channel != ConfigChannel::Beta;
        self.cfg.update_channel = ConfigChannel::Beta;
        self.saved.update_channel = ConfigChannel::Beta;
        changed
    }

    /// 清空旧渠道的发布信息,并让在途检查的回调过期。
    pub(crate) fn reset_updates(&mut self) {
        self.update_generation = self.update_generation.wrapping_add(1);
        self.updates = UpdateState::Idle;
        self.release = None;
    }

    /// 开始一次检查,返回本次代际号;正在检查或下载时返回 None。
    pub(crate) fn begin_update_check(&mut self) -> Option<u64> {
        if matches!(
            self.updates,
            UpdateState::Checking | UpdateState::Installing(_)
        ) {
            return None;
        }
        self.update_generation = self.update_generation.wrapping_add(1);
        self.release = None;
        self.updates = UpdateState::Checking;
        self.say(Notice::Info, "正在检查更新…");
        Some(self.update_generation)
    }

    /// 后台任务没能启动(拿不到窗口句柄或 spawn 失败):恢复成可重试状态。
    ///
    /// 只处理仍在 Checking 且代际匹配的请求,避免迟到的失败覆盖新检查。
    pub(crate) fn abort_update_check(
        &mut self,
        generation: u64,
        reason: impl Into<String>,
    ) -> bool {
        if generation != self.update_generation || !matches!(self.updates, UpdateState::Checking) {
            return false;
        }
        let reason = reason.into();
        self.updates = UpdateState::Failed(reason.clone());
        self.say(Notice::Error, format!("检查更新失败:{reason}"));
        true
    }

    /// 应用后台检查结果;过期代际返回 false,什么都不改。
    pub(crate) fn finish_update_check(
        &mut self,
        generation: u64,
        channel: Channel,
        result: Result<Check, String>,
    ) -> bool {
        if generation != self.update_generation || !matches!(self.updates, UpdateState::Checking) {
            return false;
        }
        match result {
            Ok(Check::Latest) => {
                self.updates = UpdateState::Latest;
                let message = match channel {
                    Channel::Stable => "稳定渠道没有更新的正式版",
                    Channel::Beta => "已是最新版本",
                };
                self.say(Notice::Success, message);
            }
            Ok(Check::LatestPrereleaseOnStable) => {
                self.updates = UpdateState::Latest;
                let current = if self.current.is_empty() {
                    "当前版本".to_string()
                } else {
                    format!("当前版本 {}", self.current)
                };
                self.say(
                    Notice::Info,
                    format!(
                        "{current} 是预发布版;稳定渠道只检查正式版,\
                         要跟进预发布更新请把「更新渠道」切到测试"
                    ),
                );
            }
            Ok(Check::NoRelease) => {
                self.updates = UpdateState::NoRelease;
                self.say(Notice::Info, "仓库里还没有可安装的掠影 Release");
            }
            Ok(Check::Available(release)) => {
                let version = release.version.clone();
                self.release = Some(release);
                self.updates = UpdateState::Available(version.clone());
                self.say(
                    Notice::Success,
                    format!("发现新版本 {version},点右上角「安装 {version}」下载并安装"),
                );
            }
            Err(error) => {
                self.updates = UpdateState::Failed(error.clone());
                self.say(Notice::Error, format!("检查更新失败:{error}"));
            }
        }
        true
    }

    /// 确认安装:进入下载中并取出发布元数据。
    pub(crate) fn begin_install(&mut self) -> Option<Release> {
        if !matches!(self.updates, UpdateState::Available(_)) {
            return None;
        }
        let release = self.release.clone()?;
        self.updates = UpdateState::Installing(release.version.clone());
        self.say(
            Notice::Info,
            format!("正在下载掠影 {} 安装包…", release.version),
        );
        Some(release)
    }

    /// 下载或启动安装器失败:恢复可重试的 Available 并保留原因。
    pub(crate) fn install_failed(&mut self, error: impl Into<String>) {
        let UpdateState::Installing(version) = &self.updates else {
            return;
        };
        let version = version.clone();
        let error = error.into();
        self.updates = UpdateState::Available(version.clone());
        self.say(Notice::Error, format!("安装掠影 {version} 失败:{error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::model::{Button, Id};
    use crate::settings::schema::PageId;
    use crate::settings::view::{Action, PageColors, ids};

    fn available(settings: &mut Settings, version: &str) {
        let generation = settings.begin_update_check().expect("可以开始检查");
        assert!(settings.finish_update_check(
            generation,
            Channel::Beta,
            Ok(Check::Available(Release::test(version))),
        ));
    }

    fn update_button(settings: &Settings) -> Button {
        settings
            .page_view(PageId::About, &PageColors::default())
            .header_button
            .expect("关于页有更新按钮")
    }

    fn about_notice(settings: &Settings) -> String {
        settings
            .page_view(PageId::About, &PageColors::default())
            .notice
    }

    /// Available 状态下点按钮必须派发安装动作,不能又去检查更新。
    #[test]
    fn available_click_dispatches_install_update() {
        let mut settings = Settings {
            current: "0.3.0-beta.4".into(),
            ..Settings::default()
        };
        available(&mut settings, "0.3.0-beta.10");
        assert_eq!(
            settings.activate(&Id::new(ids::UPDATE, 0)),
            Some(Action::InstallUpdate("0.3.0-beta.10".to_string()))
        );
    }

    /// 检查中与下载中按钮禁用,重复点击不再派发动作。
    #[test]
    fn checking_and_installing_disable_the_button() {
        let mut settings = Settings::default();
        let generation = settings.begin_update_check().expect("可以开始检查");
        let button = update_button(&settings);
        assert!(!button.enabled);
        assert_eq!(settings.activate(&Id::new(ids::UPDATE, 0)), None);

        assert!(settings.finish_update_check(
            generation,
            Channel::Beta,
            Ok(Check::Available(Release::test("0.3.0-beta.10"))),
        ));
        assert!(settings.begin_install().is_some());
        let button = update_button(&settings);
        assert!(!button.enabled, "下载期间不能再点");
        assert!(button.text.contains("正在下载"), "{}", button.text);
        assert_eq!(settings.activate(&Id::new(ids::UPDATE, 0)), None);
    }

    /// 切渠道清掉旧发布与旧状态,旧代际的结果回来也不认。
    #[test]
    fn switching_channel_clears_old_state_and_ignores_stale_result() {
        let mut settings = Settings {
            current: "0.2.0".into(),
            ..Settings::default()
        };
        available(&mut settings, "0.4.0-beta.1");
        let stale_generation = settings.update_generation;

        settings.activate(&Id::new(ids::CHANNEL, 1));
        assert!(matches!(settings.updates, UpdateState::Idle));
        assert!(settings.release.is_none());

        let applied = settings.finish_update_check(
            stale_generation,
            Channel::Stable,
            Ok(Check::Available(Release::test("9.9.9"))),
        );
        assert!(!applied, "旧渠道的结果必须丢弃");
        assert!(matches!(settings.updates, UpdateState::Idle));
        assert!(settings.release.is_none());
    }

    /// 新检查开始后,上一次检查的迟到结果同样作废。
    #[test]
    fn stale_generation_from_previous_check_is_ignored() {
        let mut settings = Settings::default();
        let first = settings.begin_update_check().expect("第一次检查");
        settings.reset_updates();
        let second = settings.begin_update_check().expect("重新检查");
        assert_ne!(first, second);
        assert!(!settings.finish_update_check(first, Channel::Beta, Ok(Check::Latest)));
        assert!(matches!(settings.updates, UpdateState::Checking));
        assert!(settings.finish_update_check(second, Channel::Beta, Ok(Check::NoRelease)));
        assert!(matches!(settings.updates, UpdateState::NoRelease));
    }

    /// 拿不到窗口句柄 / spawn 失败时不能永远停在 Checking。
    #[test]
    fn failed_start_restores_retryable_state() {
        let mut settings = Settings::default();
        let generation = settings.begin_update_check().expect("可以开始检查");
        assert!(settings.abort_update_check(generation, "无法获取设置窗口句柄"));

        let button = update_button(&settings);
        assert!(button.enabled, "失败后按钮必须恢复可点");
        assert!(button.text.contains("重试"), "{}", button.text);
        assert!(matches!(settings.updates, UpdateState::Failed(_)));
        assert!(about_notice(&settings).contains("无法获取设置窗口句柄"));
    }

    /// NoRelease 与 Failed 都要在页脚说清,旧消息不能挡住失败详情。
    #[test]
    fn no_release_and_failure_are_visible() {
        let mut settings = Settings::default();
        let generation = settings.begin_update_check().expect("可以开始检查");
        settings.finish_update_check(generation, Channel::Beta, Ok(Check::NoRelease));
        assert!(about_notice(&settings).contains("Release"));
        let button = update_button(&settings);
        assert!(button.enabled);
        assert_eq!(button.text, "检查更新");

        settings.say(Notice::Info, "旧的页脚消息");
        let generation = settings.begin_update_check().expect("可以重试");
        settings.finish_update_check(generation, Channel::Beta, Err("DNS 解析失败".into()));
        assert!(matches!(settings.updates, UpdateState::Failed(_)));
        assert!(about_notice(&settings).contains("DNS 解析失败"));
        assert_eq!(settings.notice, Notice::Error);
    }

    /// 下载失败恢复 Available,可以直接再点安装。
    #[test]
    fn install_failure_restores_available() {
        let mut settings = Settings::default();
        available(&mut settings, "0.3.0-beta.10");
        let release = settings.begin_install().expect("有发布元数据");
        assert_eq!(release.version, "0.3.0-beta.10");
        assert!(matches!(settings.updates, UpdateState::Installing(_)));

        settings.install_failed("网络超时");
        assert!(matches!(
            settings.updates,
            UpdateState::Available(ref version) if version == "0.3.0-beta.10"
        ));
        assert!(settings.release.is_some());
        assert_eq!(settings.notice, Notice::Error);
        assert!(about_notice(&settings).contains("网络超时"));
        assert_eq!(
            settings.activate(&Id::new(ids::UPDATE, 0)),
            Some(Action::InstallUpdate("0.3.0-beta.10".to_string()))
        );
    }

    /// 预发布版只在用户没显式选渠道时默认走测试渠道。
    #[test]
    fn prerelease_defaults_to_beta_without_overriding_explicit_choice() {
        let mut implicit = Settings::default();
        assert!(implicit.apply_channel_default("0.3.0-beta.4"));
        assert_eq!(implicit.cfg.update_channel, ConfigChannel::Beta);
        assert_eq!(implicit.saved.update_channel, ConfigChannel::Beta);
        assert!(!implicit.apply_channel_default("0.3.0-beta.4"));
        assert!(!implicit.apply_channel_default("0.3.0"));

        let mut explicit = Settings::default();
        explicit.cfg.update_channel_explicit = true;
        explicit.saved.update_channel_explicit = true;
        assert!(!explicit.apply_channel_default("0.3.0-beta.4"));
        assert_eq!(explicit.cfg.update_channel, ConfigChannel::Stable);
        assert_eq!(explicit.saved.update_channel, ConfigChannel::Stable);
    }

    /// 稳定渠道下预发布版没有正式版更新时,页脚提示切到测试渠道。
    #[test]
    fn stable_prerelease_hint_is_visible() {
        let mut settings = Settings {
            current: "0.3.0-beta.4".into(),
            ..Settings::default()
        };
        settings.cfg.update_channel_explicit = true;
        let generation = settings.begin_update_check().expect("可以开始检查");
        settings.finish_update_check(
            generation,
            Channel::Stable,
            Ok(Check::LatestPrereleaseOnStable),
        );
        let notice = about_notice(&settings);
        assert!(notice.contains("预发布版"), "{notice}");
        assert!(notice.contains("测试"), "{notice}");
    }
}
