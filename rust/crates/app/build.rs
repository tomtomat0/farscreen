//! Embeds `dist/{ui,web,assets}` into release builds (4.1), and gives the program its icon,
//! version and manifest (7.3).

use std::env;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// Per-monitor DPI v2, UTF-8 and long paths. The shell needs the first (see its crate docs).
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="app.farscreen.desktop" version="1.0.0.0"/>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
        processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>
"#;

/// The folders of `dist/` that the program serves or shows.
const FOLDERS: [&str; 3] = ["ui", "web", "assets"];

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let out = PathBuf::from(env::var("OUT_DIR")?);
    let dist = manifest_dir.join("..").join("..").join("..").join("dist");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=FARSCREEN_RELEASE");
    println!("cargo::rustc-check-cfg=cfg(farscreen_release)");
    if env::var("FARSCREEN_RELEASE").as_deref() == Ok("1") {
        println!("cargo::rustc-cfg=farscreen_release");
    }

    let embed = env::var("PROFILE").as_deref() == Ok("release");
    let mut list = String::from("static FILES: &[(&str, &[u8])] = &[\n");
    if embed {
        for folder in FOLDERS {
            let root = dist.join(folder);
            if !root.is_dir() {
                return Err(format!("{} is missing: run npm run build", root.display()).into());
            }
            println!("cargo::rerun-if-changed={}", root.display());
            let mut files = Vec::new();
            collect(&root, &mut files)?;
            files.sort();
            for file in files {
                let relative = file
                    .strip_prefix(&dist)?
                    .to_string_lossy()
                    .replace('\\', "/");
                println!("cargo::rerun-if-changed={}", file.display());
                writeln!(list, "    ({relative:?}, include_bytes!({:?})),", file)?;
            }
        }
    }
    list.push_str("];\n");
    fs::write(out.join("assets.rs"), list)?;

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let icon = dist.join("assets").join("icon.ico");
        let mut resource = winresource::WindowsResource::new();
        resource
            .set("FileDescription", "Farscreen")
            .set("ProductName", "Farscreen")
            .set("InternalName", "Farscreen")
            .set("OriginalFilename", "Farscreen.exe")
            .set("LegalCopyright", "GPL-3.0-or-later");
        if icon.is_file() {
            println!("cargo::rerun-if-changed={}", icon.display());
            resource.set_icon(&icon.to_string_lossy());
        } else if embed {
            return Err(format!("{} is missing: run npm run build", icon.display()).into());
        }
        if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu") {
            replace_default_manifest(&out)?;
        } else {
            resource.set_manifest(MANIFEST);
        }
        resource.compile_for("Farscreen")?;
    }
    Ok(())
}

/// MinGW's gcc links its own `default-manifest.o`, and two manifests break the link or leave
/// Windows a choice. gcc looks in `-B` folders first, so ours takes that name there.
fn replace_default_manifest(out: &Path) -> Result<(), Box<dyn Error>> {
    let folder = out.join("manifest");
    fs::create_dir_all(&folder)?;
    let manifest = folder.join("Farscreen.manifest");
    fs::write(&manifest, MANIFEST)?;
    let script = folder.join("manifest.rc");
    let path = manifest.to_string_lossy().replace('\\', "/");
    fs::write(&script, format!("1 24 \"{path}\"\n"))?;
    let object = folder.join("default-manifest.o");
    let made = std::process::Command::new("windres")
        .arg("-i")
        .arg(&script)
        .arg("-o")
        .arg(&object)
        .args(["-O", "coff"])
        .status()?;
    if !made.success() {
        return Err("windres could not compile the manifest".into());
    }
    let prefix = format!("{}/", folder.to_string_lossy().replace('\\', "/"));
    println!("cargo::rustc-link-arg-bin=Farscreen=-B{prefix}");
    Ok(())
}

fn collect(folder: &Path, files: &mut Vec<PathBuf>) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() {
            collect(&path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}
