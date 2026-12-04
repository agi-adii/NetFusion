#![windows_subsystem = "windows"]

use std::env;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

const NETFUSION_EXE: &[u8] = include_bytes!("../target/release/netfusion.exe");
const WEBVIEW2_DLL: &[u8] = include_bytes!("../target/release/WebView2Loader.dll");
const CREATE_NO_WINDOW: u32 = 0x08000000;

fn needs_update(path: &PathBuf, expected: &[u8]) -> bool {
    match fs::read(path) {
        Ok(existing) => existing != expected,
        Err(_) => true,
    }
}

fn write_replacing_locked(path: &PathBuf, bytes: &[u8]) {
    if fs::write(path, bytes).is_err() {
        let old_path = path.with_extension("old");
        let _ = fs::remove_file(&old_path);
        let _ = fs::rename(path, &old_path);
        let _ = fs::write(path, bytes);
        let _ = fs::remove_file(&old_path);
    }
}

fn main() {
    let base_dir = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("Programs")
        .join("NetFusion");

    let _ = fs::create_dir_all(&base_dir);

    let dll_path = base_dir.join("WebView2Loader.dll");
    let exe_path = base_dir.join("NetFusion.exe");

    if needs_update(&dll_path, WEBVIEW2_DLL) {
        write_replacing_locked(&dll_path, WEBVIEW2_DLL);
    }

    if needs_update(&exe_path, NETFUSION_EXE) {
        write_replacing_locked(&exe_path, NETFUSION_EXE);
    }

    // Launch installed NetFusion.exe immediately for instant startup
    let _ = Command::new(&exe_path).current_dir(&base_dir).spawn();

    // Asynchronously ensure Desktop & Start Menu shortcuts exist
    let exe_str = exe_path.to_string_lossy().replace('\'', "''");
    let dir_str = base_dir.to_string_lossy().replace('\'', "''");
    let ps_script = format!(
        "$ws = New-Object -ComObject WScript.Shell; \
         $desktop = [Environment]::GetFolderPath('Desktop'); \
         $startMenu = [Environment]::GetFolderPath('Programs'); \
         foreach ($folder in @($desktop, $startMenu)) {{ \
             if ($folder -and (Test-Path $folder)) {{ \
                 $lnkPath = Join-Path $folder 'NetFusion.lnk'; \
                 $exeOnFolder = Join-Path $folder 'NetFusion.exe'; \
                 if (-not (Test-Path $lnkPath) -and -not (Test-Path $exeOnFolder)) {{ \
                     $lnk = $ws.CreateShortcut($lnkPath); \
                     $lnk.TargetPath = '{exe_str}'; \
                     $lnk.WorkingDirectory = '{dir_str}'; \
                     $lnk.IconLocation = '{exe_str},0'; \
                     $lnk.Description = 'NetFusion — Multipath Internet Bonding & Download Manager'; \
                     $lnk.Save(); \
                 }} \
             }} \
         }}"
    );

    let _ = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &ps_script,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}
