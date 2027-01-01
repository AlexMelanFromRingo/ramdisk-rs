use std::env;

/// Включает отложенную загрузку WinFsp.
///
/// DLL лежит в каталоге установки WinFsp, которого нет в PATH. Отложенная
/// загрузка даёт программе стартовать, найти библиотеку через реестр и
/// показать понятную ошибку, если WinFsp не установлен.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let var = |name: &str| env::var(name).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") != "windows" || var("CARGO_CFG_TARGET_ENV") != "msvc" {
        return;
    }

    let dll = match var("CARGO_CFG_TARGET_ARCH").as_str() {
        "x86_64" => "winfsp-x64.dll",
        "x86" => "winfsp-x86.dll",
        "aarch64" => "winfsp-a64.dll",
        other => panic!("WinFsp не поддерживает архитектуру {other}"),
    };
    println!("cargo:rustc-link-lib=dylib=delayimp");
    println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
}
