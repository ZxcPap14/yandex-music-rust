/// Имя приложения для людей: заголовок окна, трей, диспетчер задач, Discord, список устройств
/// в аккаунте Яндекса. В коде доступно как `env!("APP_NAME")`.
const APP_NAME: &str = "Яндекс Музыка Rust";

fn main() {
    println!("cargo:rustc-env=APP_NAME={APP_NAME}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let output = std::process::Command::new("xcrun")
            .args(["--sdk", "macosx", "clang", "--print-runtime-dir"])
            .output().expect("Не удалось найти среду выполнения clang");
        assert!(output.status.success(), "Не удалось определить каталог clang");
        let directory = String::from_utf8(output.stdout).expect("Неверный путь clang");
        let directory = directory.trim();
        assert!(std::path::Path::new(directory).join("libclang_rt.osx.a").is_file(), "Не найдена библиотека clang_rt.osx");
        println!("cargo:rustc-link-search=native={directory}");
        println!("cargo:rustc-link-lib=static=clang_rt.osx");
    }
    let root = if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        "ui/mobile/app.slint"
    } else {
        "ui/app.slint"
    };
    slint_build::compile_with_config(
        root,
        slint_build::CompilerConfiguration::new().with_style("fluent".into()),
    )
    .unwrap();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        resources::embed();
    }
}

mod resources {
    use super::APP_NAME;
    use std::path::{Path, PathBuf};

    pub fn embed() {
        println!("cargo:rerun-if-env-changed=RC");
        let rc = std::env::var_os("RC")
            .map(PathBuf::from)
            .or_else(find_rc)
            .unwrap_or_else(|| PathBuf::from("rc.exe"));
        let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
        let icon = Path::new(env!("CARGO_MANIFEST_DIR")).join("icons").join("app.ico");
        println!("cargo:rerun-if-changed={}", icon.display());
        std::fs::copy(&icon, out.join("app.ico")).expect("icons/app.ico");
        let script = format!("#pragma code_page(65001)\n1 ICON \"app.ico\"\n1 24 \"app.manifest\"\n{}", version_info());
        std::fs::write(out.join("app.rc"), script).unwrap();
        println!("cargo:rerun-if-changed=packaging/windows/app.manifest");
        std::fs::write(
            out.join("app.manifest"),
            include_bytes!("packaging/windows/app.manifest"),
        ).unwrap();

        let res = out.join("app.res");
        let status = std::process::Command::new(rc)
            .current_dir(&out)
            .args(["/nologo", "/c", "65001", "/fo"])
            .arg(&res)
            .arg("app.rc")
            .status()
            .expect("Windows resource compiler not found. Set RC to rc.exe or llvm-rc.");
        assert!(status.success(), "Windows resource compilation failed: {status}");
        println!("cargo:rustc-link-arg={}", res.display());
    }

    fn version_info() -> String {
        let version = std::env::var("CARGO_PKG_VERSION").unwrap();
        let exe = std::env::var("CARGO_PKG_NAME").unwrap();
        let nums: Vec<&str> = version.split(['.', '-']).take(3).collect();
        let num = format!("{},0", nums.join(","));
        format!(
            r#"1 VERSIONINFO
FILEVERSION {num}
PRODUCTVERSION {num}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "041904B0"
    BEGIN
      VALUE "FileDescription", "{APP_NAME}"
      VALUE "ProductName", "{APP_NAME}"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
      VALUE "InternalName", "{exe}"
      VALUE "OriginalFilename", "{exe}.exe"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x419, 1200
  END
END
"#
        )
    }

    fn find_rc() -> Option<PathBuf> {
        let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut vers: Vec<PathBuf> = std::fs::read_dir(kits).ok()?.filter_map(|e| e.ok().map(|e| e.path())).collect();
        vers.sort();
        vers.into_iter().rev().map(|v| v.join("x64").join("rc.exe")).find(|p| p.exists())
    }
}
