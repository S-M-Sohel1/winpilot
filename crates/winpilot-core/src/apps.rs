//! Finding and launching apps from the Start menu's app list (classic and Store apps alike).

use anyhow::{Result, anyhow, bail};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, KF_FLAG_DEFAULT, SHGetKnownFolderItem,
    SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PWSTR, w};

pub struct App {
    pub name: String,
    /// Store app id (AUMID) or path, as `shell:AppsFolder\<id>` accepts.
    pub id: String,
}

fn take(p: PWSTR) -> String {
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Every app in the Start menu's "All apps" list.
pub fn list() -> Result<Vec<App>> {
    unsafe {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        let mut out = Vec::new();
        loop {
            let mut batch: [Option<IShellItem>; 32] = Default::default();
            let mut got = 0u32;
            items.Next(&mut batch, Some(&mut got))?;
            if got == 0 {
                break;
            }
            for item in batch.iter().take(got as usize).flatten() {
                let name = item.GetDisplayName(SIGDN_NORMALDISPLAY).map(take).unwrap_or_default();
                let id = item.GetDisplayName(SIGDN_PARENTRELATIVEPARSING).map(take).unwrap_or_default();
                if !name.is_empty() && !id.is_empty() {
                    out.push(App { name, id });
                }
            }
        }
        Ok(out)
    }
}

/// Best match for `query`: exact name, then name starting with it, then containing it.
pub fn find(query: &str) -> Result<App> {
    let q = query.trim().to_lowercase();
    let apps = list()?;
    let pick = |f: &dyn Fn(&str) -> bool| apps.iter().filter(|a| f(&a.name.to_lowercase())).min_by_key(|a| a.name.len());
    let found = pick(&|n| n == q).or_else(|| pick(&|n| n.starts_with(&q))).or_else(|| pick(&|n| n.contains(&q)));
    found.map(|a| App { name: a.name.clone(), id: a.id.clone() }).ok_or_else(|| {
        anyhow!("no app named \"{query}\" in the Start menu; try the program file name, like notepad.exe")
    })
}

fn shell_open(target: &str) -> Result<()> {
    let r = unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(target), None, None, SW_SHOWNORMAL) };
    if r.0 as isize <= 32 {
        bail!("Windows couldn't open \"{target}\" (code {})", r.0 as isize);
    }
    Ok(())
}

/// Opens an app by Start-menu name, or a program like `notepad.exe`. Returns what was opened.
pub fn open(query: &str) -> Result<String> {
    let q = query.trim();
    if q.is_empty() {
        bail!("give an app name");
    }
    let looks_like_program = q.to_lowercase().ends_with(".exe") || q.contains('\\') || q.contains('/');
    if !looks_like_program && let Ok(app) = find(q) {
        shell_open(&format!("shell:AppsFolder\\{}", app.id))?;
        return Ok(app.name);
    }
    shell_open(q)?;
    Ok(q.to_string())
}
