//! Puts icons, the version and the manifest into the program file.

use winresource::WindowsResource;

/// Icons number 2 and up, the same as in `src\icons.rs`. Number 1 is the program itself.
const ICONS: [&str; 9] = ["zip", "7z", "rar", "tar", "comic", "disc", "archive", "picture", "book"];

const MANIFEST: &str = r#"
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
<assemblyIdentity type="win32" name="DobongZip" version="$VERSION.0"/>
<trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
<security><requestedPrivileges><requestedExecutionLevel level="asInvoker" uiAccess="false"/></requestedPrivileges></security>
</trustInfo>
<dependency><dependentAssembly>
<assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
</dependentAssembly></dependency>
<compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
<application><supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/></application>
</compatibility>
<application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings>
<dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
<dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
<longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
</windowsSettings></application>
</assembly>
"#;

/// The name of the program for a Windows in Korean. All others show the one in English, which is among the other resources.
fn in_korean() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let numbers = version.replace('.', ",");
    format!(
        r#"
LANGUAGE 0x12, 0x01
1 VERSIONINFO
FILEVERSION {numbers},0
PRODUCTVERSION {numbers},0
FILEOS 0x40004
FILETYPE 0x1
{{
BLOCK "StringFileInfo"
{{
BLOCK "041204b0"
{{
VALUE "FileDescription", "도봉집"
VALUE "ProductName", "도봉집"
VALUE "OriginalFilename", "DobongZip.exe"
VALUE "LegalCopyright", "7-Zip © Igor Pavlov"
VALUE "FileVersion", "{version}"
VALUE "ProductVersion", "{version}"
}}
}}
BLOCK "VarFileInfo"
{{
VALUE "Translation", 0x412, 0x4b0
}}
}}
"#
    )
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icons");
    let mut resource = WindowsResource::new();
    resource.set_language(0x0409);
    // Shown in "Open with", in the Task Manager and in the properties of the file.
    resource.set("FileDescription", "DobongZip");
    resource.set("ProductName", "DobongZip");
    resource.set("OriginalFilename", "DobongZip.exe");
    resource.set("LegalCopyright", "7-Zip © Igor Pavlov");
    resource.set_manifest(&MANIFEST.trim().replace("$VERSION", env!("CARGO_PKG_VERSION")));
    resource.set_icon_with_id("assets/icons/app.ico", "1");
    for (i, name) in ICONS.iter().enumerate() {
        resource.set_icon_with_id(&format!("assets/icons/{name}.ico"), &(i + 2).to_string());
    }
    resource.append_rc_content(&in_korean());
    resource.compile().unwrap();
}