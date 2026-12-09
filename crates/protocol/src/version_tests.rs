//! 版本比较的纯逻辑测试;Linux 上直接跑。

use super::*;

#[test]
fn orders_release_versions() {
    assert!(is_newer("0.2.0", "0.1.9"));
    assert!(is_newer("0.2.0", "0.2.0-beta.1"));
    assert!(is_newer("0.2.0-beta.2", "0.2.0-beta.1"));
    assert!(is_newer("v1.0.0", "0.9.9"));
    assert!(!is_newer("0.2.0", "0.2.0"));
    assert!(!is_newer("0.1.0", "0.1.0"));
}

#[test]
fn handles_build_metadata_and_invalid_versions() {
    assert!(is_newer("1.0.1+ci", "1.0.0"));
    assert!(!is_newer("1.0.0+ci", "1.0.0+release"));
    assert!(!is_newer("2.0", "1.0.0"));
}
