//! Installing, replacing and removing the program. The program is its own installer.

use crate::{gui, service, update};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::core::{w, Interface, Result, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const UNINSTALL: PCWSTR = w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Glide");

/// Asked from Windows rather than the environment, which a user's programs can change.
fn known_folder(id: &windows::core::GUID) -> PathBuf {
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).expect("Windows folder");
        let text = path.to_string().expect("Windows folder name");
        CoTaskMemFree(Some(path.0 as *const _));
        text.into()
    }
}

pub fn folder() -> PathBuf {
    known_folder(&FOLDERID_ProgramFiles).join("Glide")
}

pub fn program() -> PathBuf {
    folder().join("glide.exe")
}

fn shortcut() -> PathBuf {
    known_folder(&FOLDERID_CommonPrograms).join("Glide.lnk")
}

/// Whether this process runs from the installed copy.
pub fn installed() -> bool {
    std::env::current_exe().is_ok_and(|p| p.to_string_lossy().eq_ignore_ascii_case(&program().to_string_lossy()))
}

/// Runs this program as administrator with `arguments` and waits. An error if it was refused.
pub fn run_elevated(arguments: &str) -> io::Result<()> {
    let program = HSTRING::from(std::env::current_exe()?.as_path());
    let arguments = HSTRING::from(arguments);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(program.as_ptr()),
        lpParameters: PCWSTR(arguments.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info)?;
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        if code == 0 { Ok(()) } else { Err(io::Error::other("it did not finish")) }
    }
}

/// Starts the installed copy once this process has ended.
pub fn start_installed() -> io::Result<()> {
    Command::new(program()).args(["--wait-for", &std::process::id().to_string()]).spawn().map(drop)
}

pub fn wait_for(process: u32) {
    unsafe {
        if let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, process) {
            WaitForSingleObject(process, 10_000);
            let _ = CloseHandle(process);
        }
    }
}

/// Puts `data` in place of the file `target`, which may be a running program.
pub fn replace(target: &Path, data: &[u8]) -> io::Result<()> {
    let fresh = target.with_extension("new");
    std::fs::write(&fresh, data)?;
    let old = target.with_file_name(format!("glide-{:x}.old", crate::random_u64()));
    let moved = target.exists();
    if moved {
        // A running program cannot be overwritten, but it can be renamed.
        std::fs::rename(target, &old)?;
    }
    if let Err(e) = std::fs::rename(&fresh, target) {
        if moved {
            std::fs::rename(&old, target)?;
        }
        return Err(e);
    }
    let _ = std::fs::remove_file(&old);
    Ok(())
}

/// Removes programs that were still running when they were replaced.
pub fn clean(folder: &Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("glide-") && name.ends_with(".old") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn netsh(arguments: &[&str]) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    let tool = known_folder(&FOLDERID_System).join("netsh.exe");
    let status = Command::new(tool).args(["advfirewall", "firewall"]).args(arguments).creation_flags(CREATE_NO_WINDOW.0).status()?;
    if status.success() { Ok(()) } else { Err(io::Error::other("the firewall rule could not be changed")) }
}

unsafe fn create_shortcut() -> Result<()> {
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
    link.SetPath(&HSTRING::from(program().as_path()))?;
    link.SetDescription(w!("One mouse and keyboard for several PCs"))?;
    link.cast::<IPersistFile>()?.Save(&HSTRING::from(shortcut().as_path()), true)
}

/// Explorer would otherwise keep showing the icon it remembers for this program.
fn show_new_icon() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

fn set_text(name: PCWSTR, text: &str) -> Result<()> {
    let text = HSTRING::from(text);
    let size = (text.len() as u32 + 1) * 2;
    unsafe { RegSetKeyValueW(HKEY_LOCAL_MACHINE, UNINSTALL, name, REG_SZ.0, Some(text.as_ptr().cast()), size) }.ok()
}

fn register() -> Result<()> {
    set_text(w!("DisplayName"), "Glide")?;
    set_text(w!("DisplayVersion"), env!("CARGO_PKG_VERSION"))?;
    set_text(w!("InstallLocation"), &folder().to_string_lossy())?;
    set_text(w!("UninstallString"), &format!("\"{}\" --uninstall", program().display()))
}

/// The administrator part of installing: copies this very program.
pub fn install() -> io::Result<()> {
    let source = std::env::current_exe()?;
    let data = std::fs::read(&source)?;
    std::fs::create_dir_all(folder())?;
    clean(&folder());
    replace(&program(), &data)?;
    // With its signature, this copy can pass itself on to other PCs as an update.
    match std::fs::read(source.with_file_name(update::SIGNATURE_FILE)) {
        Ok(signature) if update::verify(&data, &signature).is_ok() => std::fs::write(folder().join(update::SIGNATURE_FILE), signature)?,
        _ => {
            let _ = std::fs::remove_file(folder().join(update::SIGNATURE_FILE));
        }
    }
    let rule = format!("program={}", program().display());
    let _ = netsh(&["delete", "rule", "name=Glide"]);
    netsh(&["add", "rule", "name=Glide", "dir=in", "action=allow", &rule, "profile=private,domain"])?;
    unsafe { create_shortcut()? };
    register()?;
    show_new_icon();
    service::restart()?;
    Ok(())
}

/// The administrator part of an update. The file may come from anywhere, so it is checked here,
/// and what was checked is what gets written.
pub fn apply_update(path: &Path) -> io::Result<()> {
    put_in_place(&std::fs::read(path)?, &std::fs::read(path.with_extension("sig"))?)?;
    if installed() {
        show_new_icon();
        service::restart()?;
    }
    Ok(())
}

/// Replaces this program file by a newer signed one.
pub fn put_in_place(data: &[u8], signature: &[u8]) -> io::Result<()> {
    update::verify_newer(data, signature).map_err(io::Error::other)?;
    let target = std::env::current_exe()?;
    let folder = target.parent().ok_or_else(|| io::Error::other("no folder"))?;
    clean(folder);
    replace(&target, data)?;
    std::fs::write(folder.join(update::SIGNATURE_FILE), signature)
}

/// The administrator part of removing. Settings stay in the user's profile.
pub fn uninstall() -> io::Result<()> {
    service::forbid()?;
    let _ = netsh(&["delete", "rule", "name=Glide"]);
    let _ = std::fs::remove_file(shortcut());
    unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, UNINSTALL) }.ok()?;
    for name in [update::SIGNATURE_FILE, "service.log"] {
        let _ = std::fs::remove_file(folder().join(name));
    }
    clean(&folder());
    // This program itself can only go at the next restart. A new name keeps that from hitting a
    // copy installed in the meantime; the folder goes only if it is empty by then.
    let old = folder().join(format!("glide-{:x}.old", crate::random_u64()));
    std::fs::rename(program(), &old)?;
    for path in [old, folder()] {
        unsafe { MoveFileExW(&HSTRING::from(path.as_path()), PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT)? };
    }
    Ok(())
}

/// Offers installation when the file is called setup, and returns whether it did.
pub fn setup(identity: &HSTRING) -> bool {
    let is_setup = std::env::current_exe().ok().and_then(|p| Some(p.file_stem()?.to_string_lossy().to_lowercase().contains("setup")));
    if is_setup != Some(true) {
        return false;
    }
    if gui::ask("Install Glide on this PC?") {
        gui::stop_running(identity);
        match run_elevated("--install").and_then(|_| start_installed()) {
            Ok(()) => {}
            Err(e) => gui::error(&format!("Glide was not installed: {e}")),
        }
    }
    true
}

pub fn ask_uninstall(identity: &HSTRING) {
    if gui::ask("Remove Glide from this PC? Your settings and pairing stay in your user profile.") {
        gui::stop_running(identity);
        match run_elevated("--uninstall-now") {
            Ok(()) => {
                let _ = crate::set_autostart(false);
                gui::inform("Glide was removed.");
            }
            Err(e) => gui::error(&format!("Glide was not removed: {e}")),
        }
    }
}

/// Replaces a copy that runs from another folder by an installed one.
pub fn install_and_switch() -> io::Result<()> {
    run_elevated("--install")?;
    start_installed()?;
    crate::input::quit();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_program_can_be_replaced() {
        let folder = std::env::temp_dir().join(format!("glide-replace-{:x}", crate::random_u64()));
        std::fs::create_dir(&folder).unwrap();
        let target = folder.join("glide.exe");
        std::fs::copy(known_folder(&FOLDERID_System).join("ping.exe"), &target).unwrap();
        let mut running = Command::new(&target).args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        replace(&target, b"new").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
        running.kill().unwrap();
        running.wait().unwrap();
        clean(&folder);
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
