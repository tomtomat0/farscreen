//! The calls that change something on this computer: elevation, opening URIs, power requests,
//! the sign-in entry and the file dialog. Tests replace each of them with a fake (see
//! `Seams`); only `Platform::new` uses these.

use crate::on_thread;
use crate::seams::{Elevated, Elevator, Launcher, LoginStore, Picker, Power};
use farscreen_core::{AppInfo, Task};
use farscreen_model::{ErrorCode, FarscreenError};
use std::any::Any;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, HANDLE, HWND, WAIT_OBJECT_0, WIN32_ERROR,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired,
    PowerSetRequest,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, KEY_READ, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
    RegCloseKey, RegDeleteKeyValueW, RegGetValueW, RegOpenKeyExW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FileOpenDialog, IFileOpenDialog,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    SIGDN_FILESYSPATH, ShellExecuteExW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

/// The Windows folder, for programs of the system.
pub(crate) fn system_root() -> String {
    std::env::var("SystemRoot")
        .or_else(|_| std::env::var("windir"))
        .unwrap_or_else(|_| r"C:\Windows".into())
}

pub(crate) fn real_seams(_app: &AppInfo) -> crate::seams::Seams {
    use crate::{input, scripts, vdd};
    crate::seams::Seams {
        scripts: Rc::new(scripts::PowerShell::new()),
        elevator: Rc::new(RunAs),
        vdd: Rc::new(vdd::VddClient::new(vdd::VDD_PIPE)),
        launcher: Rc::new(Shell),
        power: Rc::new(PowerRequests),
        login: Rc::new(RunKey),
        picker: Rc::new(FileDialog),
        sink: Arc::new(input::send::SendInputSink),
        exe: std::env::current_exe().unwrap_or_default(),
        input: input::InputTiming::default(),
        switch_wait: Duration::from_secs(25),
        switch_poll: Duration::from_millis(1500),
    }
}

/// COM for the calling thread, single-threaded as the shell wants it.
struct Com;

impl Com {
    fn init() -> Self {
        // SAFETY: paired with CoUninitialize in drop, on the same thread.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Self
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: see `init`.
        unsafe { CoUninitialize() };
    }
}

// ---- elevation ------------------------------------------------------------------------------------

/// `ShellExecuteEx` with the verb `runas`: Windows shows its administrator prompt.
pub(crate) struct RunAs;

impl Elevator for RunAs {
    fn run(&self, program: String, arguments: String) -> Task<Elevated> {
        let task = on_thread("elevate", move || run_as(&program, &arguments));
        Box::pin(async move { task.await.unwrap_or(Elevated::Failed) })
    }
}

fn run_as(program: &str, arguments: &str) -> Elevated {
    let _com = Com::init();
    let (program, arguments) = (HSTRING::from(program), HSTRING::from(arguments));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(program.as_ptr()),
        lpParameters: PCWSTR(arguments.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: the strings outlive the call; the process handle is closed below.
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        let cancelled = e.code() == ERROR_CANCELLED.to_hresult();
        return if cancelled {
            Elevated::Cancelled
        } else {
            tracing::warn!("could not start {program:?} as administrator: {e}");
            Elevated::Failed
        };
    }
    let process = info.hProcess;
    if process.is_invalid() {
        return Elevated::Failed;
    }
    let mut code = 0u32;
    // SAFETY: a valid process handle we own until CloseHandle.
    let finished = unsafe { WaitForSingleObject(process, 120_000) } == WAIT_OBJECT_0
        && unsafe { GetExitCodeProcess(process, &mut code) }.is_ok();
    // SAFETY: closed once.
    let _ = unsafe { CloseHandle(process) };
    crate::seams::elevated_outcome(finished.then_some(i64::from(code)))
}

// ---- URIs ---------------------------------------------------------------------------------------

/// `ShellExecute` with the verb `open`, and the registry for URI schemes.
pub(crate) struct Shell;

impl Launcher for Shell {
    fn scheme_registered(&self, scheme: &str) -> bool {
        let mut key = HKEY::default();
        let scheme = HSTRING::from(scheme);
        // SAFETY: reads only; the key is closed below.
        let opened = unsafe { RegOpenKeyExW(HKEY_CLASSES_ROOT, &scheme, None, KEY_READ, &mut key) };
        if opened.is_ok() {
            // SAFETY: opened above.
            let _ = unsafe { RegCloseKey(key) };
        }
        opened.is_ok()
    }

    fn open(&self, target: String) -> Task<io::Result<()>> {
        let task = on_thread("open", move || {
            let _com = Com::init();
            let target = HSTRING::from(target);
            // SAFETY: the strings outlive the call.
            let result = unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    &target,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            // Values above 32 mean success.
            if result.0 as usize > 32 {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "ShellExecute returned {}",
                    result.0 as usize
                )))
            }
        });
        Box::pin(async move { task.await? })
    }
}

// ---- power requests -----------------------------------------------------------------------------

/// Of `REASON_CONTEXT`; in a feature of the windows crate we do not otherwise need.
const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;

/// `PowerCreateRequest`: shows in `powercfg /requests` with a reason.
pub(crate) struct PowerRequests;

struct Request {
    handle: HANDLE,
    display: bool,
}

impl Drop for Request {
    fn drop(&mut self) {
        // SAFETY: the handle and the requests set on it are ours.
        unsafe {
            let _ = PowerClearRequest(self.handle, PowerRequestSystemRequired);
            if self.display {
                let _ = PowerClearRequest(self.handle, PowerRequestDisplayRequired);
            }
            let _ = CloseHandle(self.handle);
        }
    }
}

impl Power for PowerRequests {
    fn request(&self, display: bool) -> io::Result<Box<dyn Any>> {
        let reason = w!("Farscreen is sending to another screen");
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            // The system copies the text; the API takes it as mutable but does not write.
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(reason.as_ptr().cast_mut()),
            },
        };
        // SAFETY: `context` is valid for the call.
        let handle = unsafe { PowerCreateRequest(&context) }.map_err(io::Error::other)?;
        let request = Request {
            handle,
            display: false,
        };
        // SAFETY: a valid request handle.
        unsafe { PowerSetRequest(handle, PowerRequestSystemRequired) }.map_err(io::Error::other)?;
        let mut request = request;
        if display {
            // SAFETY: as above.
            unsafe { PowerSetRequest(handle, PowerRequestDisplayRequired) }
                .map_err(io::Error::other)?;
            request.display = true;
        }
        Ok(Box::new(request))
    }
}

// ---- the sign-in entry --------------------------------------------------------------------------

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const APPROVED: PCWSTR =
    w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");
/// The value name, as Electron wrote it for older versions.
const NAME: PCWSTR = w!("Farscreen");

/// The per-user Run key, as Windows and the Task Manager use it.
pub(crate) struct RunKey;

fn read_value(
    key: PCWSTR,
    kind: windows::Win32::System::Registry::REG_ROUTINE_FLAGS,
) -> io::Result<Option<Vec<u8>>> {
    let mut size = 0u32;
    // SAFETY: asks for the size only.
    let first = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            NAME,
            kind,
            None,
            None,
            Some(&mut size),
        )
    };
    if first == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(first)?;
    let mut data = vec![0u8; size as usize];
    // SAFETY: `data` has the size the system asked for.
    let second = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            NAME,
            kind,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if second == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(second)?;
    data.truncate(size as usize);
    Ok(Some(data))
}

fn check(error: WIN32_ERROR) -> io::Result<()> {
    if error.is_ok() {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(error.0 as i32))
    }
}

fn delete_value(key: PCWSTR) -> io::Result<()> {
    // SAFETY: deletes one named value of our own.
    let result = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, NAME) };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    check(result)
}

impl LoginStore for RunKey {
    fn command_line(&self) -> io::Result<Option<String>> {
        let Some(bytes) = read_value(RUN, RRF_RT_REG_SZ)? else {
            return Ok(None);
        };
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| u16::from_le_bytes(b))
            .take_while(|&u| u != 0)
            .collect();
        Ok(Some(String::from_utf16_lossy(&units)))
    }

    fn approval(&self) -> io::Result<Option<Vec<u8>>> {
        read_value(APPROVED, RRF_RT_REG_BINARY)
    }

    fn set_command_line(&self, command: Option<&str>) -> io::Result<()> {
        let Some(command) = command else {
            return delete_value(RUN);
        };
        let units: Vec<u16> = command.encode_utf16().chain([0]).collect();
        let size = u32::try_from(units.len() * 2).map_err(io::Error::other)?;
        // SAFETY: `units` is a NUL-terminated string of `size` bytes.
        let result = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN,
                NAME,
                REG_SZ.0,
                Some(units.as_ptr().cast()),
                size,
            )
        };
        check(result)
    }

    fn clear_approval(&self) -> io::Result<()> {
        delete_value(APPROVED)
    }
}

// ---- the file dialog ----------------------------------------------------------------------------

const VIDEO: &str =
    "*.mp4;*.m4v;*.mov;*.mkv;*.webm;*.avi;*.ts;*.m2ts;*.mts;*.mpg;*.mpeg;*.wmv;*.flv;*.ogv;*.3gp";
const AUDIO: &str = "*.mp3;*.m4a;*.aac;*.flac;*.wav;*.ogg;*.oga;*.opus;*.wma;*.aiff;*.aif;*.ac3";
const IMAGE: &str = "*.jpg;*.jpeg;*.png;*.gif;*.webp;*.bmp;*.avif";

/// The Windows file dialog, on a thread of its own because it waits for the user.
pub(crate) struct FileDialog;

impl Picker for FileDialog {
    fn pick(&self, owner: Option<isize>) -> Task<Result<Vec<PathBuf>, FarscreenError>> {
        let task = on_thread("file-dialog", move || pick(owner));
        Box::pin(async move {
            let failed = |e: &dyn std::fmt::Display| {
                tracing::warn!("file dialog failed: {e}");
                FarscreenError::new(ErrorCode::Internal, "Windows did not show the file dialog.")
            };
            match task.await {
                Ok(Ok(paths)) => Ok(paths),
                Ok(Err(e)) => Err(failed(&e)),
                Err(e) => Err(failed(&e)),
            }
        })
    }
}

fn pick(owner: Option<isize>) -> windows::core::Result<Vec<PathBuf>> {
    let _com = Com::init();
    let all = HSTRING::from(format!("{VIDEO};{AUDIO};{IMAGE}"));
    let (video, audio, image) = (
        HSTRING::from(VIDEO),
        HSTRING::from(AUDIO),
        HSTRING::from(IMAGE),
    );
    let filters = [
        (w!("Video, music and pictures"), PCWSTR(all.as_ptr())),
        (w!("Video"), PCWSTR(video.as_ptr())),
        (w!("Music"), PCWSTR(audio.as_ptr())),
        (w!("Pictures"), PCWSTR(image.as_ptr())),
        (w!("All files"), w!("*.*")),
    ]
    .map(|(name, spec)| COMDLG_FILTERSPEC {
        pszName: name,
        pszSpec: spec,
    });
    // SAFETY: COM is initialised on this thread; every string outlives the dialog.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(
            dialog.GetOptions()? | FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM,
        )?;
        dialog.SetFileTypes(&filters)?;
        dialog.SetTitle(w!("Choose files to send"))?;
        // The owner window belongs to the main thread; Windows allows that for dialogs.
        let owner = owner.map(|h| HWND(h as *mut _));
        if let Err(e) = dialog.Show(owner) {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(Vec::new());
            }
            return Err(e);
        }
        let items = dialog.GetResults()?;
        let mut paths = Vec::new();
        for i in 0..items.GetCount()? {
            let name = items.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let text = name.to_string();
            CoTaskMemFree(Some(name.0.cast_const().cast()));
            if let Ok(text) = text {
                paths.push(PathBuf::from(text));
            }
        }
        Ok(paths)
    }
}
