//! Native Windows Open / Save As dialogs for curve import/export.
//!
//! We keep this small Win32 wrapper local instead of adding a webview/file-manager
//! dependency: the app is a native Slint desktop process, so the standard Windows
//! file pickers are the expected interaction.

use std::path::{Path, PathBuf};

#[cfg(windows)]
mod windows {
    use super::{Path, PathBuf};
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, GetSaveFileNameW, OPENFILENAMEW,
        OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
        OFN_PATHMUSTEXIST,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn dialog_error() -> String {
        let code = unsafe { CommDlgExtendedError() };
        format!("Windows 文件对话框失败（错误码 {code}）")
    }

    fn base(filename: Option<&str>, initial_dir: Option<&Path>) -> (Vec<u16>, Option<Vec<u16>>) {
        let mut file = vec![0u16; 32768];
        if let Some(name) = filename {
            let encoded: Vec<u16> = name.encode_utf16().collect();
            let count = encoded.len().min(file.len() - 1);
            file[..count].copy_from_slice(&encoded[..count]);
        }
        let dir = initial_dir.map(|path| wide(&path.to_string_lossy()));
        (file, dir)
    }

    pub fn open(title: &str, filter: &str, initial_dir: Option<&Path>) -> Result<Option<PathBuf>, String> {
        let filter_w = wide(filter);
        // Callers pass pairs ending with one NUL; wide() adds the second NUL.
        let title_w = wide(title);
        let (mut file, dir_w) = base(None, initial_dir);
        let mut ofn: OPENFILENAMEW = unsafe { zeroed() };
        ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = ptr::null_mut::<c_void>();
        ofn.lpstrFilter = filter_w.as_ptr();
        ofn.nFilterIndex = 1;
        ofn.lpstrFile = file.as_mut_ptr();
        ofn.nMaxFile = file.len() as u32;
        ofn.lpstrTitle = title_w.as_ptr();
        if let Some(dir) = &dir_w { ofn.lpstrInitialDir = dir.as_ptr(); }
        ofn.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
        let ok = unsafe { GetOpenFileNameW(&mut ofn) };
        if ok == 0 {
            let code = unsafe { CommDlgExtendedError() };
            return if code == 0 { Ok(None) } else { Err(dialog_error()) };
        }
        let end = file.iter().position(|part| *part == 0).unwrap_or(file.len());
        Ok(Some(PathBuf::from(String::from_utf16_lossy(&file[..end]))))
    }

    pub fn save(title: &str, filename: &str, filter: &str, default_ext: &str,
        initial_dir: Option<&Path>) -> Result<Option<PathBuf>, String> {
        let filter_w = wide(filter);
        let title_w = wide(title);
        let ext_w = wide(default_ext);
        let (mut file, dir_w) = base(Some(filename), initial_dir);
        let mut ofn: OPENFILENAMEW = unsafe { zeroed() };
        ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = ptr::null_mut::<c_void>();
        ofn.lpstrFilter = filter_w.as_ptr();
        ofn.nFilterIndex = 1;
        ofn.lpstrFile = file.as_mut_ptr();
        ofn.nMaxFile = file.len() as u32;
        ofn.lpstrTitle = title_w.as_ptr();
        if let Some(dir) = &dir_w { ofn.lpstrInitialDir = dir.as_ptr(); }
        ofn.lpstrDefExt = ext_w.as_ptr();
        ofn.Flags = OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST
            | OFN_HIDEREADONLY | OFN_NOCHANGEDIR;
        let ok = unsafe { GetSaveFileNameW(&mut ofn) };
        if ok == 0 {
            let code = unsafe { CommDlgExtendedError() };
            return if code == 0 { Ok(None) } else { Err(dialog_error()) };
        }
        let end = file.iter().position(|part| *part == 0).unwrap_or(file.len());
        let mut path = PathBuf::from(String::from_utf16_lossy(&file[..end]));
        if path.extension().is_none() { path.set_extension(default_ext); }
        Ok(Some(path))
    }

    pub fn pick_folder(title: &str) -> Result<Option<PathBuf>, String> {
        use ::windows::core::HSTRING;
        use ::windows::Win32::Foundation::HWND;
        use ::windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
        use ::windows::Win32::UI::Shell::{
            FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST,
            FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
        };
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

        // 使用现代 IFileOpenDialog 文件夹模式。旧式 SHBrowseForFolderW 在部分
        // 系统上会卡住，并且 hwndOwner 为 NULL 时还可能被主窗口挡住。
        let dialog: IFileOpenDialog = match unsafe {
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
        } {
            Ok(dialog) => dialog,
            Err(error) => return Err(format!("无法创建文件夹选择对话框：{error}")),
        };
        let options = match unsafe { dialog.GetOptions() } {
            Ok(options) => options,
            Err(error) => return Err(format!("无法读取文件夹选择选项：{error}")),
        };
        if let Err(error) = unsafe {
            dialog.SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
        } {
            return Err(format!("无法设置文件夹选择模式：{error}"));
        }
        if let Err(error) = unsafe { dialog.SetTitle(&HSTRING::from(title)) } {
            return Err(format!("无法设置文件夹选择标题：{error}"));
        }
        let owner = HWND(unsafe { GetForegroundWindow() });
        if let Err(error) = unsafe { dialog.Show(Some(owner)) } {
            // E_ABORT / ERROR_CANCELLED 都代表用户取消，不是错误。
            let code = error.code().0;
            if code == 0x800704C7u32 as i32 || code == 0x80004004u32 as i32 { return Ok(None); }
            return Err(format!("文件夹选择对话框失败：{error}"));
        }
        let item = match unsafe { dialog.GetResult() } {
            Ok(item) => item,
            Err(error) => return Err(format!("无法取得所选择的文件夹：{error}")),
        };
        let raw = match unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) } {
            Ok(raw) => raw,
            Err(error) => return Err(format!("无法读取所选择的文件夹路径：{error}")),
        };
        let path = match unsafe { raw.to_string() } {
            Ok(path) => path,
            Err(error) => {
                unsafe { CoTaskMemFree(raw.0 as *const c_void); }
                return Err(format!("选择的文件夹路径无法解码：{error}"));
            }
        };
        unsafe { CoTaskMemFree(raw.0 as *const c_void); }
        Ok(Some(PathBuf::from(path)))
    }
}

#[cfg(windows)]
pub fn open(title: &str, filter: &str, initial_dir: Option<&Path>) -> Result<Option<PathBuf>, String> {
    windows::open(title, filter, initial_dir)
}

#[cfg(windows)]
pub fn save(title: &str, filename: &str, filter: &str, default_ext: &str,
    initial_dir: Option<&Path>) -> Result<Option<PathBuf>, String> {
    windows::save(title, filename, filter, default_ext, initial_dir)
}

#[cfg(windows)]
pub fn pick_folder(title: &str) -> Result<Option<PathBuf>, String> {
    windows::pick_folder(title)
}

#[cfg(not(windows))]
pub fn open(_title: &str, _filter: &str, _initial_dir: Option<&Path>) -> Result<Option<PathBuf>, String> {
    Err("当前平台未接入原生文件打开对话框".into())
}

#[cfg(not(windows))]
pub fn save(_title: &str, _filename: &str, _filter: &str, _default_ext: &str,
    _initial_dir: Option<&Path>) -> Result<Option<PathBuf>, String> {
    Err("当前平台未接入原生文件另存为对话框".into())
}

#[cfg(not(windows))]
pub fn pick_folder(_title: &str) -> Result<Option<PathBuf>, String> {
    Err("当前平台未接入原生文件夹选择对话框".into())
}

#[cfg(windows)]
pub fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    let target = if path.is_file() { path } else { path.parent().unwrap_or(path) };
    let argument = if path.is_file() {
        format!("/select,{}", path.display())
    } else {
        target.display().to_string()
    };
    std::process::Command::new("explorer.exe")
        .arg(argument)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("无法打开文件管理器：{error}"))
}

#[cfg(not(windows))]
pub fn reveal_in_explorer(_path: &Path) -> Result<(), String> {
    Err("当前平台未接入文件管理器定位".into())
}

pub const CURVE_FILTER: &str = "曲线文件 (*.csv;*.rdb)\0*.csv;*.rdb\0CSV 文件 (*.csv)\0*.csv\0RDB 文件 (*.rdb)\0*.rdb\0";
pub const CSV_FILTER: &str = "CSV 曲线 (*.csv)\0*.csv\0";
pub const RDB_FILTER: &str = "RDB 曲线 (*.rdb)\0*.rdb\0";
pub const RPD_FILTER: &str = "RPD 报文 (*.rpd)\0*.rpd\0";
pub const PD_CSV_FILTER: &str = "PD 报文 CSV (*.csv)\0*.csv\0";
pub const CAPTURE_CSV_FILTER: &str = "抓包报文 CSV (*.csv)\0*.csv\0";
