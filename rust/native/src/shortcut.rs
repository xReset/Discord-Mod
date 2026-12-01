//! Keeps "Discord" in Start/PowerToys search pointing at this app.
//!
//! PowerToys Run and Command Palette list apps from Start-menu shortcuts. Discord's Squirrel
//! updater rewrites `Discord Inc\Discord.lnk` on updates (only if it exists) and that shortcut
//! carries Discord's AppUserModelID, so search could open stock Discord. On every launch we:
//! - recreate `Programs\Discord.lnk` fresh (no Discord app id) pointing at this exe, and
//! - back up and remove the Squirrel `Discord Inc\Discord.lnk`, so updates cannot bring it back.

#[cfg(windows)]
const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$exe = $args[0]
$progs = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
$backup = Join-Path $env:APPDATA 'dcmod-native\original-shortcuts'
$sh = New-Object -ComObject WScript.Shell
$out = @()
$root = Join-Path $progs 'Discord.lnk'
$marker = Join-Path $env:APPDATA 'dcmod-native\shortcut-v2'
$ok = (Test-Path -LiteralPath $root) -and ($sh.CreateShortcut($root).TargetPath -eq $exe) -and (Test-Path -LiteralPath $marker)
if (-not $ok) {
  if (Test-Path -LiteralPath $root) { Remove-Item -LiteralPath $root -Force }
  $l = $sh.CreateShortcut($root)
  $l.TargetPath = $exe
  $l.WorkingDirectory = Split-Path $exe
  $l.IconLocation = "$exe,0"
  $l.Description = 'Discord'
  $l.Save()
  New-Item -ItemType File -Force -Path $marker | Out-Null
  $out += 'recreated Programs\Discord.lnk'
}
$squirrel = Join-Path $progs 'Discord Inc\Discord.lnk'
if (Test-Path -LiteralPath $squirrel) {
  New-Item -ItemType Directory -Force -Path $backup | Out-Null
  $target = $sh.CreateShortcut($squirrel).TargetPath
  if ($target -ne $exe) { Copy-Item -LiteralPath $squirrel (Join-Path $backup 'Discord Inc_Discord.latest.lnk') -Force }
  Remove-Item -LiteralPath $squirrel -Force
  $out += "removed Discord Inc\Discord.lnk (was $target)"
}
# Claim Discord's AppUserModelID on our shortcut. Search (PowerToys, Start) lists apps by this
# id; without it the shell keeps resolving "Discord" to stock Discord's cached entry.
$aumid = 'com.squirrel.Discord.Discord'
Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices;
public static class Lnk {
  [ComImport, Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  interface IPropertyStore { void GetCount(out uint c); void GetAt(uint i, out PK k); void GetValue(ref PK k, [Out] PV v); void SetValue(ref PK k, [In] PV v); void Commit(); }
  [StructLayout(LayoutKind.Sequential, Pack = 4)] struct PK { public Guid f; public uint p; }
  [StructLayout(LayoutKind.Sequential)] class PV { public ushort vt; ushort a, b, c; public IntPtr p; IntPtr q; }
  [DllImport("shell32.dll")] static extern int SHGetPropertyStoreFromParsingName([MarshalAs(UnmanagedType.LPWStr)] string path, IntPtr bc, int flags, ref Guid iid, out IPropertyStore ps);
  public static string Get(string path) {
    Guid iid = typeof(IPropertyStore).GUID; IPropertyStore ps;
    if (SHGetPropertyStoreFromParsingName(path, IntPtr.Zero, 0, ref iid, out ps) != 0) return null;
    var k = new PK { f = new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3"), p = 5 }; var v = new PV();
    ps.GetValue(ref k, v); return v.vt == 31 ? Marshal.PtrToStringUni(v.p) : null;
  }
  public static void Set(string path, string id) {
    Guid iid = typeof(IPropertyStore).GUID; IPropertyStore ps;
    Marshal.ThrowExceptionForHR(SHGetPropertyStoreFromParsingName(path, IntPtr.Zero, 2, ref iid, out ps));
    var k = new PK { f = new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3"), p = 5 };
    var v = new PV { vt = 31, p = Marshal.StringToCoTaskMemUni(id) };
    ps.SetValue(ref k, v); ps.Commit();
  }
}
'@
if ([Lnk]::Get($root) -ne $aumid) { [Lnk]::Set($root, $aumid); $out += "set AppUserModelID $aumid" }
$out -join '; '
"#;

/// Must match the shortcut's AppUserModelID so the taskbar and search treat us as "Discord".
pub const AUMID: &str = "com.squirrel.Discord.Discord";

/// Run before any window exists.
pub fn set_process_app_id() {
    #[cfg(windows)]
    {
        #[link(name = "shell32")]
        unsafe extern "system" {
            fn SetCurrentProcessExplicitAppUserModelID(id: *const u16) -> i32;
        }
        let wide: Vec<u16> = AUMID.encode_utf16().chain([0]).collect();
        unsafe { SetCurrentProcessExplicitAppUserModelID(wide.as_ptr()) };
    }
}

/// Repair the Start-menu entry in the background; logs what changed.
pub fn ensure_start_menu() {
    #[cfg(windows)]
    std::thread::spawn(|| {
        use std::os::windows::process::CommandExt;
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        // Only the installed release build owns the shortcut, not dev/test builds.
        if !exe.to_string_lossy().to_lowercase().contains("\\release\\") {
            return;
        }
        let result = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
            ])
            .arg(format!(
                "& {{{SCRIPT}}} '{}'",
                exe.display().to_string().replace('\'', "''")
            ))
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .output();
        match result {
            Ok(o) if o.status.success() => {
                let msg = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !msg.is_empty() {
                    crate::logger::info("shortcut", msg);
                }
            }
            Ok(o) => crate::logger::warn(
                "shortcut",
                format!(
                    "repair failed: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
            ),
            Err(e) => crate::logger::warn("shortcut", format!("powershell failed: {e}")),
        }
    });
}
