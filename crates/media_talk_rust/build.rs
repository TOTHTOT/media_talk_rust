fn main() {
    // Slint 的布局测量在字段很多时会递归得比较深; 默认 1MB 主线程栈
    // 在设置页 (十几个 KitTextField) 会溢出. Windows MSVC 直接放大
    // 主线程栈; 其他平台沿用系统默认, 由设备侧 ulimit/service 控制.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-arg=/STACK:8388608");
    }
}
