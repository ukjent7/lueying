//! 辅助程序的退出码约定:0 = 成功,非 0 = 失败。
//!
//! 安装包与 CI 只看退出码;`--start-server` 起不来时不能假装成功。
//! 纯函数放在这里,Linux 上也能单测。

/// `--start-server` 的结果 → 进程退出码。
pub(crate) fn start_server_exit_code(result: &Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_server_success_is_zero() {
        assert_eq!(start_server_exit_code(&Ok(())), 0);
    }

    #[test]
    fn start_server_failure_is_nonzero() {
        let code = start_server_exit_code(&Err("找不到程序目录".to_string()));
        assert_ne!(code, 0, "起服务失败必须返回非零退出码");
        assert_eq!(code, 1);
    }
}
