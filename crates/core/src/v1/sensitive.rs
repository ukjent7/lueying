/// 任何单个字符串进入队列前的硬长度上限(字符数)。
pub const MAX_TEXT_CHARS: usize = 64;
/// 视为「长数字串」的最短连续数字数。6 位覆盖最短验证码,同时覆盖
/// 11 位手机号、16～19 位银行卡号与 18 位证件号(规格 4.10 列举项)。
pub const MIN_DIGIT_RUN: usize = 6;

/// 不含分隔符的 ASCII 混合串达到该长度即按高熵/超长标识符拦截。
pub const MAX_ASCII_RUN: usize = 32;

// ---------------------------------------------------------------------------
// 敏感内容过滤
// ---------------------------------------------------------------------------

/// 高风险内容的粗分类。只用于统计与否决,不携带任何原文。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum SensitiveKind {
    /// 密码、验证码、令牌、访问密钥等凭据关键词。
    Credential,
    /// 长数字串:验证码、电话、证件号、银行卡号。
    DigitRun,
    /// 邮箱地址。
    Email,
    /// URL。
    Url,
    /// 文件路径。
    FilePath,
    /// 高熵字符串或超长标识符。
    HighEntropy,
    /// 超过 [`MAX_TEXT_CHARS`] 的超长文本。
    Overlong,
    /// 含控制字符,疑似编码块或二进制串。
    Control,
}

/// 判断一段文本是否属于高风险敏感内容。
///
/// 规则是模式匹配的保守近似:宁可多拦截,也不把凭据写进长期记忆。
/// 空文本不算敏感(由结构校验另行拒绝)。
pub fn classify_sensitive(text: &str) -> Option<SensitiveKind> {
    if text.is_empty() {
        return None;
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Some(SensitiveKind::Overlong);
    }
    if text.chars().any(char::is_control) {
        return Some(SensitiveKind::Control);
    }

    // URL / 文件路径优先:两者都绝不能进入长期记忆。
    if text.contains("://")
        || text.starts_with("www.")
        || text.starts_with("http")
        || text.contains("\\\\")
    {
        return Some(SensitiveKind::Url);
    }
    if text.contains('/') || text.contains('\\') {
        return Some(SensitiveKind::FilePath);
    }
    if text.contains('@') {
        return Some(SensitiveKind::Email);
    }

    // 凭据关键词:CJK 与 ASCII 两条都不区分大小写。
    let lowered = text.to_ascii_lowercase();
    const CREDENTIAL_MARKERS: [&str; 14] = [
        "password",
        "passwd",
        "secret",
        "token",
        "bearer",
        "sk-",
        "ghp_",
        "xoxb-",
        "akia",
        "apikey",
        "api_key",
        "密码",
        "验证码",
        "口令",
    ];
    if CREDENTIAL_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker) || text.contains(marker))
    {
        return Some(SensitiveKind::Credential);
    }

    if has_long_digit_run(text) {
        return Some(SensitiveKind::DigitRun);
    }
    if has_high_entropy_run(text) {
        return Some(SensitiveKind::HighEntropy);
    }
    None
}

/// [`classify_sensitive`] 的布尔快捷方式。
pub fn is_sensitive(text: &str) -> bool {
    classify_sensitive(text).is_some()
}

/// 跳过常见数字分隔符后,是否存在连续 [`MIN_DIGIT_RUN`] 位数字。
fn has_long_digit_run(text: &str) -> bool {
    let mut run = 0usize;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            run += 1;
            if run >= MIN_DIGIT_RUN {
                return true;
            }
        } else if matches!(ch, '-' | ' ' | '(' | ')' | '+' | '.' | '_') {
            // 分隔符不打断电话/银行卡/证件号的数字串。
        } else {
            run = 0;
        }
    }
    false
}

/// 连续的 ASCII 字母数字/编码字符块是否达到高熵或超长标识符标准。
fn has_high_entropy_run(text: &str) -> bool {
    let mut run = 0usize;
    let mut upper = false;
    let mut lower = false;
    let mut digit = false;

    let flush = |run: usize, upper: bool, lower: bool, digit: bool| {
        if run >= MAX_ASCII_RUN {
            return true;
        }
        // 20 位以上、同时含大小写与数字的 ASCII 块按疑似编码处理。
        run >= 20 && upper && lower && digit
    };

    for ch in text.chars() {
        let token = ch.is_ascii_alphanumeric() || matches!(ch, '_' | '+' | '=');
        if token {
            run += 1;
            upper |= ch.is_ascii_uppercase();
            lower |= ch.is_ascii_lowercase();
            digit |= ch.is_ascii_digit();
        } else {
            if flush(run, upper, lower, digit) {
                return true;
            }
            run = 0;
            upper = false;
            lower = false;
            digit = false;
        }
    }
    flush(run, upper, lower, digit)
}
