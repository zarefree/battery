// Build-time resources: application icon, Windows manifest and version information.
use std::path::{Path, PathBuf};

/// Kept in the build script so the source tree only needs the icon asset. The manifest requests
/// administrator privileges on release builds (so Explorer shows the UAC shield and double-clicking
/// prompts for UAC), and is required for the layered notification card, per-monitor DPI and the
/// modern heap. Debug builds use `asInvoker` so `cargo test` can launch the test harness without
/// elevation; `BATTERY_NO_ADMIN=1` provides the same escape hatch for release preview builds.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="Battery" version="1.0.0.0"/>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <!-- Release builds request elevation up front: Explorer shows the UAC shield on the exe
             icon, double-clicking prompts for UAC, and HID/task-scheduler access works. -->
        <requestedExecutionLevel level="__EXECUTION_LEVEL__" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <!-- Windows 10/11: required for the layered notification card. -->
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <!-- Windows' newer memory allocator: about 0.4 MB less resident for this program (measured). -->
      <heapType xmlns="http://schemas.microsoft.com/SMI/2020/WindowsSettings">SegmentHeap</heapType>
    </windowsSettings>
  </application>
</assembly>
"#;

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    embed(&root.join("assets/battery.ico"), "Battery");
}

/// Writes a .rc file with the application icon, manifest and version information, then links it
/// into the executable. Paths are absolute so rc.exe finds them from any directory.
fn embed(icon: &Path, description: &str) {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let manifest = out.join("app.manifest");
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut nums: Vec<String> = version.split('.').map(str::to_string).collect();
    nums.resize(4, "0".into());
    let assembly_version = nums.join(".");
    let execution_level = if std::env::var("PROFILE").as_deref() == Ok("release")
        && std::env::var_os("BATTERY_NO_ADMIN").is_none()
    {
        "requireAdministrator"
    } else {
        "asInvoker"
    };
    std::fs::write(
        &manifest,
        MANIFEST
            .replace("__EXECUTION_LEVEL__", execution_level)
            .replace(
                "version=\"1.0.0.0\"",
                &format!("version=\"{assembly_version}\""),
            ),
    )
    .unwrap();

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", icon.display());

    let comma = nums.join(",");
    let esc = |p: &Path| p.display().to_string().replace('\\', "\\\\");
    let rc = format!(
        r#"#pragma code_page(65001)
1 ICON "{ico}"
1 24 "{manifest}"
1 VERSIONINFO
FILEVERSION {comma}
PRODUCTVERSION {comma}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "080404B0"
    BEGIN
      VALUE "CompanyName", "Battery"
      VALUE "FileDescription", "{description}"
      VALUE "FileVersion", "{version}"
      VALUE "ProductName", "Battery"
      VALUE "ProductVersion", "{version}"
      VALUE "LegalCopyright", "Copyright @ 2026 zhangjl"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x804, 1200
  END
END
"#,
        ico = esc(icon),
        manifest = esc(&manifest),
    );
    let rc_path = out.join("Battery.rc");
    std::fs::write(&rc_path, rc).unwrap();
    // Link resources only into the real `Battery` binary target, not the bin test harness, so
    // `cargo test` does not inherit the requireAdministrator manifest (error 740).
    embed_resource::compile_for(&rc_path, ["Battery"], embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
