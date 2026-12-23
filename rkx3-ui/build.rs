use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    slint_build::compile("ui/main.slint").expect("Slint 界面编译失败");
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=resources/ryken-x3.ico");
    println!("cargo:rerun-if-changed=resources/ryken-x3.png");
    println!("cargo:rerun-if-env-changed=WINDRES");
    println!("cargo:rerun-if-env-changed=RC");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let icon = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("resources/ryken-x3.ico");
    let icon = icon.to_string_lossy().replace('\\', "/");
    let version = env::var("CARGO_PKG_VERSION").unwrap().replace('-', "");
    let numeric = ["MAJOR", "MINOR", "PATCH"]
        .map(|part| env::var(format!("CARGO_PKG_VERSION_{part}")).unwrap())
        .join(",");
    let rc = out.join("app.rc");
    let text = format!(
        "#pragma code_page(65001)\n\
         1 ICON \"{icon}\"\n\
         1 VERSIONINFO\n\
         FILEVERSION {numeric},0\n\
         PRODUCTVERSION {numeric},0\n\
         FILEFLAGSMASK 0x3fL\nFILEFLAGS 0\nFILEOS 0x40004L\nFILETYPE 1\nFILESUBTYPE 0\n\
         BEGIN\nBLOCK \"StringFileInfo\"\nBEGIN\nBLOCK \"040904B0\"\nBEGIN\n\
         VALUE \"CompanyName\", \"RYKEN host project contributors\\0\"\n\
         VALUE \"FileDescription\", \"RYKEN Desktop\\0\"\n\
         VALUE \"FileVersion\", \"{version}\\0\"\n\
         VALUE \"InternalName\", \"RYKEN\\0\"\n\
         VALUE \"OriginalFilename\", \"RYKEN-X3.exe\\0\"\n\
         VALUE \"ProductName\", \"RYKEN\\0\"\n\
         VALUE \"ProductVersion\", \"{version}\\0\"\n\
         END\nEND\nBLOCK \"VarFileInfo\"\nBEGIN\n\
         VALUE \"Translation\", 0x0409, 1200\nEND\nEND\n"
    );
    fs::write(&rc, text).expect("写入 Windows 资源脚本失败");
    let gnu = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu");
    let object = out.join(if gnu { "app-resource.o" } else { "app-resource.res" });
    let status = if gnu {
        Command::new(env::var_os("WINDRES").unwrap_or_else(|| "windres".into()))
            .args(["--input-format=rc", "--output-format=coff", "--target=pe-x86-64"])
            .arg(&rc).arg(&object).status()
    } else {
        Command::new(env::var_os("RC").unwrap_or_else(|| "rc".into()))
            .arg("/nologo").arg("/fo").arg(&object).arg(&rc).status()
    }.expect("无法执行资源编译器：GNU 请将 windres 加入 PATH 或设置 WINDRES；MSVC 请使用开发者命令行");
    assert!(status.success(), "Windows 资源编译失败：{status}");
    println!("cargo:rustc-link-arg-bin=RYKEN-X3={}", object.display());
}
