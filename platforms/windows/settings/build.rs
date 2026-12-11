fn main() {
    println!("cargo:rerun-if-changed=../../../installer/lueying.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut resource = winresource::WindowsResource::new();
    resource.set_icon("../../../installer/lueying.ico");
    resource.compile().expect("嵌入设置窗图标失败");
}
