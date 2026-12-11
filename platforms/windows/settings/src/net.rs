//! 设置窗的出站 HTTP:更新检查、安装包下载与扩展安装共用。外部地址只许 HTTPS,
//! 证书走系统证书库(企业根证书也认),HTTPS 不降级到 HTTP。代理按 `lueying_ext::proxy` 选。

use std::time::Duration;

use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig};

/// 下载的单个阶段上限。原来是整包 60 秒总预算;39 MiB 的安装包在
/// <0.65 MiB/s 的网络下刚好会撞线,而连接本身并没有坏。现在把 60 秒
/// 用在连接、等响应头和每次网络读上,整包与响应体都不再限总时长:
/// 只要还在持续收到字节就能下载完,真正卡死的连接仍会在 60 秒内报错。
const DOWNLOAD_STAGE_TIMEOUT: Duration = Duration::from_secs(60);

/// 访问 `url` 用的 HTTPS 客户端,带整体时限。非 2xx 按错误返回,调用方据 `StatusCode` 判断。
pub fn agent(url: &str, timeout: Duration) -> Result<Agent, String> {
    build(url, Some(timeout), true)
}

/// 更新检查用的客户端:非 2xx 也作为正常响应返回,便于读取
/// `Retry-After` 与 `X-RateLimit-Remaining` 区分限流和普通 403。
pub fn api_agent(url: &str, timeout: Duration) -> Result<Agent, String> {
    build(url, Some(timeout), false)
}

/// 大文件下载用的客户端:不设总时限,只限连接、响应头与单次网络读。
pub fn download_agent(url: &str) -> Result<Agent, String> {
    Ok(Agent::new_with_config(download_config(proxy(url)?)))
}

fn download_config(proxy: Option<ureq::Proxy>) -> ureq::config::Config {
    Agent::config_builder()
        .timeout_global(None)
        .timeout_resolve(Some(DOWNLOAD_STAGE_TIMEOUT))
        .timeout_connect(Some(DOWNLOAD_STAGE_TIMEOUT))
        .timeout_send_request(Some(DOWNLOAD_STAGE_TIMEOUT))
        .timeout_per_write(Some(DOWNLOAD_STAGE_TIMEOUT))
        .timeout_recv_response(Some(DOWNLOAD_STAGE_TIMEOUT))
        .timeout_per_read(Some(DOWNLOAD_STAGE_TIMEOUT))
        .http_status_as_error(false)
        .https_only(true)
        .proxy(proxy)
        .tls_config(tls())
        .build()
}

fn build(url: &str, timeout: Option<Duration>, status_as_error: bool) -> Result<Agent, String> {
    Ok(Agent::new_with_config(config(
        proxy(url)?,
        timeout,
        status_as_error,
    )))
}

fn config(
    proxy: Option<ureq::Proxy>,
    timeout: Option<Duration>,
    status_as_error: bool,
) -> ureq::config::Config {
    Agent::config_builder()
        .timeout_global(timeout)
        .http_status_as_error(status_as_error)
        .https_only(true)
        .proxy(proxy)
        .tls_config(tls())
        .build()
}

fn proxy(url: &str) -> Result<Option<ureq::Proxy>, String> {
    match lueying_ext::proxy::proxy_for(url) {
        Some(proxy) => {
            Ok(Some(ureq::Proxy::new(&proxy).map_err(|error| {
                format!("代理设置不可用 {proxy}: {error}")
            })?))
        }
        None => Ok(None),
    }
}

fn tls() -> TlsConfig {
    #[expect(
        deprecated,
        reason = "Retain the existing ring TLS backend during the ureq upgrade"
    )]
    let crypto = rustls::crypto::ring::default_provider();
    TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(crypto.into())
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 39 MiB 安装包在慢网下不能被整包/响应体的总时限掐断;连接、响应头
    /// 和单次读仍要有上限,真正卡死的连接才会报错。
    #[test]
    fn download_config_has_stage_timeouts_but_no_total_limits() {
        let config = download_config(None);
        let timeouts = config.timeouts();
        assert_eq!(timeouts.global, None);
        assert_eq!(timeouts.per_call, None);
        assert_eq!(timeouts.recv_body, None);
        assert_eq!(timeouts.connect, Some(DOWNLOAD_STAGE_TIMEOUT));
        assert_eq!(timeouts.recv_response, Some(DOWNLOAD_STAGE_TIMEOUT));
        assert_eq!(config.timeout_per_read(), Some(DOWNLOAD_STAGE_TIMEOUT));
        assert!(!config.http_status_as_error());
    }

    /// 更新检查要拿到 4xx 响应本身,才能读限流响应头区分 403 与 429。
    #[test]
    fn api_config_returns_status_for_header_inspection() {
        let config = config(None, Some(Duration::from_secs(15)), false);
        assert!(!config.http_status_as_error());
        assert_eq!(config.timeouts().global, Some(Duration::from_secs(15)));
    }
}
