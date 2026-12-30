use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::HKEY;
use windows::Win32::UI::Shell::Common::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Opens a file with its default application.
///
/// Mirrors how Explorer invokes an item: `ShellExecuteExW` with
/// `SEE_MASK_INVOKEIDLIST` and the owning window. This gives the launched
/// process the same shell context Explorer provides, including the OS
/// app-mode/dark theme used by the target application.
pub fn open_with_shell(path: &Path, hwnd: Option<HWND>) -> Result<()> {
    unsafe {
        let path_wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // Supply a per-launch CWD, never change the file manager's process CWD.
        let working_directory = super::working_directory::for_shell_open(path);
        let working_directory_wide: Option<Vec<u16>> =
            working_directory.map(|dir| dir.as_os_str().encode_wide().chain(Some(0)).collect());

        let mut exec_info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_INVOKEIDLIST,
            hwnd: hwnd.unwrap_or_default(),
            lpVerb: PCWSTR::null(),
            lpFile: PCWSTR(path_wide.as_ptr()),
            lpParameters: PCWSTR::null(),
            lpDirectory: working_directory_wide
                .as_ref()
                .map_or(PCWSTR::null(), |wide| PCWSTR(wide.as_ptr())),
            nShow: SW_SHOWNORMAL.0,
            hInstApp: HINSTANCE(std::ptr::null_mut()),
            lpIDList: std::ptr::null_mut(),
            lpClass: PCWSTR::null(),
            hkeyClass: HKEY::default(),
            dwHotKey: 0,
            Anonymous: Default::default(),
            hProcess: HANDLE(std::ptr::null_mut()),
        };

        if ShellExecuteExW(&mut exec_info).is_err() {
            return Err(Error::new(
                E_FAIL,
                format!("ShellExecuteExW failed for path {:?}", path),
            ));
        }

        Ok(())
    }
}

/// Opens the Windows "Open with" dialog for the given file path.
/// Uses ShellExecuteExW with the "openas" verb and SEE_MASK_INVOKEIDLIST
/// so the dialog is shown as a child of the given parent window.
pub fn open_with_dialog(path: &Path, hwnd: HWND) -> Result<()> {
    unsafe {
        let path_str = path.to_string_lossy().to_string();
        let path_wide: Vec<u16> = path_str.encode_utf16().chain(std::iter::once(0)).collect();
        let verb: Vec<u16> = "openas".encode_utf16().chain(std::iter::once(0)).collect();

        let mut exec_info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_INVOKEIDLIST,
            hwnd,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(path_wide.as_ptr()),
            lpParameters: PCWSTR::null(),
            lpDirectory: PCWSTR::null(),
            nShow: SW_SHOWNORMAL.0,
            hInstApp: HINSTANCE(std::ptr::null_mut()),
            lpIDList: std::ptr::null_mut(),
            lpClass: PCWSTR::null(),
            hkeyClass: HKEY::default(),
            dwHotKey: 0,
            Anonymous: Default::default(),
            hProcess: HANDLE(std::ptr::null_mut()),
        };

        let success = ShellExecuteExW(&mut exec_info);
        if success.is_err() {
            return Err(Error::new(
                E_FAIL,
                format!("ShellExecuteExW 'openas' failed for path {:?}", path),
            ));
        }

        Ok(())
    }
}

/// RAII guard to balance CoInitializeEx/CoUninitialize calls.
struct ComGuard;

impl ComGuard {
    fn new() -> Result<Option<Self>> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Ok(None);
        }
        if hr.is_err() {
            return Err(hr.into());
        }
        Ok(Some(Self))
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

/// Result of showing a shell context menu.
#[derive(Debug)]
pub struct ContextMenuResult {
    /// True if the menu was cancelled (dismissed without selection).
    pub was_cancelled: bool,
    /// Cursor position when the menu was dismissed (screen coordinates).
    pub cursor_x: i32,
    pub cursor_y: i32,
    /// True if right button is currently pressed (for right-click detection).
    pub right_button_down: bool,
}

const MENU_SUBCLASS_ID: usize = 0x4D54_5401;

/// Forwards menu messages to the shell so submenus such as "Send to" and
/// "Open with", and icons drawn by extensions, are filled in.
unsafe extern "system" fn menu_message_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    if matches!(
        msg,
        WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR
    ) {
        // SAFETY: `data` points to the IContextMenu owned by the caller, which
        // removes this subclass before the interface is released.
        let menu = unsafe { &*(data as *const IContextMenu) };
        if let Ok(menu3) = menu.cast::<IContextMenu3>() {
            let mut result = LRESULT(0);
            if unsafe { menu3.HandleMenuMsg2(msg, wparam, lparam, Some(&mut result)) }.is_ok() {
                return result;
            }
        } else if let Ok(menu2) = menu.cast::<IContextMenu2>() {
            if unsafe { menu2.HandleMenuMsg(msg, wparam, lparam) }.is_ok() {
                return LRESULT(0);
            }
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Shows the native Windows shell context menu at the mouse cursor for one or
/// more items that share a parent folder. With `background`, `paths` holds one
/// folder and the menu is the one for its empty space.
/// Returns Ok with info about how the menu was dismissed.
pub fn show_shell_context_menu(
    hwnd: HWND,
    paths: &[PathBuf],
    background: bool,
    extended: bool,
) -> Result<ContextMenuResult> {
    let _com_guard = ComGuard::new()?;

    // RAII guard to ensure PIDLs are always freed, even on early `?` returns.
    struct PidlGuard(*mut ITEMIDLIST);
    impl Drop for PidlGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CoTaskMemFree(Some(self.0 as _));
                }
            }
        }
    }

    // RAII guard to ensure HMENU is always destroyed, even on early `?` returns.
    struct MenuGuard(HMENU);
    impl Drop for MenuGuard {
        fn drop(&mut self) {
            if !self.0 .0.is_null() {
                unsafe {
                    let _ = DestroyMenu(self.0);
                }
            }
        }
    }

    unsafe {
        let mut cursor = POINT::default();
        GetCursorPos(&mut cursor)?;
        let (screen_x, screen_y) = (cursor.x, cursor.y);

        // Kept alive until the menu closes.
        let mut pidls = Vec::with_capacity(paths.len());
        let context_menu: IContextMenu = if background {
            let Some(folder_path) = paths.first() else {
                return Err(E_INVALIDARG.into());
            };
            let wide_path: Vec<u16> = folder_path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            SHParseDisplayName(PCWSTR(wide_path.as_ptr()), None, &mut pidl, 0, None)?;
            pidls.push(PidlGuard(pidl));
            let folder: IShellFolder = SHBindToObject(None, pidl, None)?;
            folder.CreateViewObject(hwnd)?
        } else {
            let mut children: Vec<*const ITEMIDLIST> = Vec::with_capacity(paths.len());
            let mut parent_folder: Option<IShellFolder> = None;
            for path in paths {
                let wide_path: Vec<u16> = path
                    .as_os_str()
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
                SHParseDisplayName(PCWSTR(wide_path.as_ptr()), None, &mut pidl, 0, None)?;
                pidls.push(PidlGuard(pidl));

                let mut child: *mut ITEMIDLIST = std::ptr::null_mut();
                let folder: IShellFolder = SHBindToParent(pidl, Some(&mut child))?;
                parent_folder.get_or_insert(folder);
                children.push(child as *const ITEMIDLIST);
            }
            let Some(parent_folder) = parent_folder else {
                return Err(E_INVALIDARG.into());
            };
            parent_folder.GetUIObjectOf(hwnd, &children, None)?
        };

        let hmenu = CreatePopupMenu()?;
        let menu_guard = MenuGuard(hmenu);

        if menu_guard.0 .0.is_null() {
            return Ok(ContextMenuResult {
                was_cancelled: true,
                cursor_x: screen_x,
                cursor_y: screen_y,
                right_button_down: false,
            });
        }

        context_menu
            .QueryContextMenu(
                menu_guard.0,
                0,
                1,
                0x7FFF,
                if extended {
                    CMF_NORMAL | CMF_EXTENDEDVERBS
                } else {
                    CMF_NORMAL
                },
            )
            .ok()?;

        // The menu is owned by a hidden "STATIC" window rather than MTT's own:
        // Nilesoft Shell only restyles menus from window classes it recognises.
        let owner = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("STATIC"),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )?;
        let _ = SetWindowSubclass(
            owner,
            Some(menu_message_proc),
            MENU_SUBCLASS_ID,
            &context_menu as *const IContextMenu as usize,
        );
        let _ = SetForegroundWindow(owner);

        // Outside Explorer, Nilesoft Shell takes "this folder" for its own items
        // from the working directory, so point it there while the menu is open.
        let folder = paths.first().and_then(|path| {
            if background {
                Some(path.as_path())
            } else {
                path.parent()
            }
        });
        let previous_directory = std::env::current_dir().ok();
        if let Some(folder) = folder {
            let _ = std::env::set_current_dir(folder);
        }

        let command_id = TrackPopupMenuEx(
            menu_guard.0,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
            screen_x,
            screen_y,
            owner,
            None,
        )
        .0 as u32;
        let _ = RemoveWindowSubclass(owner, Some(menu_message_proc), MENU_SUBCLASS_ID);
        let _ = SetForegroundWindow(hwnd);
        let _ = DestroyWindow(owner);

        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);

        let right_down = windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x02) < 0;

        let was_cancelled = command_id == 0;

        if command_id != 0 {
            let invoke = CMINVOKECOMMANDINFOEX {
                cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                fMask: CMIC_MASK_PTINVOKE,
                hwnd,
                lpVerb: PCSTR((command_id - 1) as usize as *const u8),
                nShow: SW_SHOWNORMAL.0,
                ptInvoke: POINT {
                    x: screen_x,
                    y: screen_y,
                },
                ..Default::default()
            };

            if let Err(error) = context_menu.InvokeCommand(
                &invoke as *const CMINVOKECOMMANDINFOEX as *const CMINVOKECOMMANDINFO,
            ) {
                log::warn!("Windows menu command failed: {error}");
            }
        }

        if let Some(previous) = previous_directory {
            let _ = std::env::set_current_dir(previous);
        }

        // pidls and menu_guard are dropped here, cleaning up PIDL and HMENU
        // regardless of which path we took.

        Ok(ContextMenuResult {
            was_cancelled,
            cursor_x: cursor.x,
            cursor_y: cursor.y,
            right_button_down: right_down,
        })
    }
}
