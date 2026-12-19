//! WebView2 without a wrapper crate: the environment (browser processes) and one page per window.
//!
//! Direct use of the COM interfaces is what makes a full teardown, the path of a dropped file and
//! the choice of browser switches possible. Everything here runs on the shell thread.

use std::{cell::Cell, ffi::c_void, path::Path};

use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, BrowserProcessExitedEventHandler,
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, DownloadStartingEventHandler,
    Microsoft::Web::WebView2::Win32::*, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    PermissionRequestedEventHandler, ProcessFailedEventHandler, WebMessageReceivedEventHandler,
    WebResourceRequestedEventHandler, take_pwstr,
};
use windows::{
    Win32::{
        Foundation::{E_POINTER, HWND, RECT},
        System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LoadLibraryExW,
        },
        UI::Shell::SHCreateMemStream,
    },
    core::{BOOL, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, PWSTR, Result as WinResult, s, w},
};

use crate::{
    assets::{Assets, content_type},
    error::{Result, ShellError},
    theme::Theme,
};

/// Served by us through WebResourceRequested. A `.localhost` name never leaves this computer, and
/// https makes the page a secure context, which the clipboard needs.
pub const ORIGIN: &str = "https://farscreen.localhost/";
/// The policy of src/ui/index.html, sent as a header too so that it does not depend on the page.
/// `frame-ancestors` only works in a header.
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
    img-src http://127.0.0.1:* data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const BRIDGE: &str = include_str!("bridge.js");

/// Oldest runtime with every interface that must not fail (drag regions and dropped files).
const OLDEST_RUNTIME: &str = "123.0.2420.47";

type CreateEnvironment =
    unsafe extern "system" fn(PCWSTR, PCWSTR, *mut c_void, *mut c_void) -> HRESULT;

/// Starts the browser; `done` runs later from the message loop.
///
/// The loader is looked up here instead of being linked, so that the tray runs without it in
/// memory and a missing file is an error message instead of a program that does not start.
pub fn create_environment(
    data_folder: &Path,
    switches: &str,
    done: impl FnOnce(WinResult<ICoreWebView2Environment>) + 'static,
) -> Result<()> {
    std::fs::create_dir_all(data_folder)
        .map_err(|e| ShellError::DataFolder(data_folder.to_owned(), e))?;
    // SAFETY: the signature is the one in WebView2.h, and the library is never unloaded.
    let create = unsafe {
        let loader = LoadLibraryExW(
            w!("WebView2Loader.dll"),
            None,
            LOAD_LIBRARY_SEARCH_APPLICATION_DIR,
        )
        .map_err(ShellError::Loader)?;
        let found = GetProcAddress(loader, s!("CreateCoreWebView2EnvironmentWithOptions"))
            .ok_or_else(|| ShellError::Loader(windows::core::Error::from_thread()))?;
        std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateEnvironment>(found)
    };
    let options = CoreWebView2EnvironmentOptions::default();
    // SAFETY: nothing else uses `options` yet.
    unsafe {
        options.set_additional_browser_arguments(switches.to_owned());
        options.set_target_compatible_browser_version(OLDEST_RUNTIME.to_owned());
        options.set_enable_tracking_prevention(false);
    }
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |status, environment| {
            done(status.and_then(|()| environment.ok_or_else(|| E_POINTER.into())));
            Ok(())
        },
    ));
    let folder = HSTRING::from(data_folder.as_os_str());
    // SAFETY: all pointers are valid for the call; WebView2 takes its own references.
    unsafe {
        create(
            PCWSTR::null(),
            PCWSTR(folder.as_ptr()),
            options.as_raw(),
            handler.as_raw(),
        )
    }
    .ok()
    .map_err(ShellError::WebView)
}

/// `exited` runs when the last browser process of the environment is gone.
pub fn on_browser_exit(
    environment: &ICoreWebView2Environment,
    exited: impl Fn() + 'static,
) -> WinResult<()> {
    let environment: ICoreWebView2Environment5 = environment.cast()?;
    let handler = BrowserProcessExitedEventHandler::create(Box::new(move |_, _| {
        exited();
        Ok(())
    }));
    let mut token = 0;
    // SAFETY: the token outlives the call.
    unsafe { environment.add_BrowserProcessExited(&handler, &mut token) }
}

pub fn create_controller(
    environment: &ICoreWebView2Environment,
    parent: HWND,
    done: impl FnOnce(WinResult<Controller>) + 'static,
) -> WinResult<()> {
    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |status, controller| {
            let controller = controller.map(Controller);
            done(status.and_then(|()| controller.ok_or_else(|| E_POINTER.into())));
            Ok(())
        },
    ));
    // SAFETY: WebView2 checks that the parent window still exists.
    unsafe { environment.CreateCoreWebView2Controller(parent, &handler) }
}

pub enum PageEvent {
    /// JSON of a message from bridge.js, with the paths of the files sent along.
    Message {
        json: String,
        files: Vec<String>,
    },
    Failed {
        kind: i32,
    },
    /// index.html could not be loaded.
    NotLoaded {
        status: i32,
    },
}

/// Closed on drop: otherwise the browser processes stay until the last COM reference is gone.
pub struct Controller(ICoreWebView2Controller);

impl Drop for Controller {
    fn drop(&mut self) {
        // SAFETY: on the thread that created it.
        let _ = unsafe { self.0.Close() };
    }
}

/// The web content of one window. Closed on drop.
pub struct WebView {
    controller: Controller,
    view: ICoreWebView2,
    size: Cell<(i32, i32)>,
    revealed: Cell<bool>,
}

impl WebView {
    pub fn new(
        environment: &ICoreWebView2Environment,
        controller: Controller,
        assets: std::rc::Rc<dyn Assets>,
        theme: &Theme,
        dev: bool,
        event: impl Fn(PageEvent) + 'static,
    ) -> WinResult<Self> {
        // SAFETY (whole function): COM calls on the thread that created the objects, with
        // pointers to locals that outlive each call.
        let view = unsafe { controller.0.CoreWebView2()? };
        let this = Self {
            controller,
            view,
            size: Cell::default(),
            revealed: Cell::new(false),
        };
        this.set_theme(theme)?;
        this.lock_down(dev)?;
        this.serve(environment, assets)?;
        this.listen(event)?;
        let added =
            AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|status, _| {
                status
            }));
        unsafe {
            this.view
                .AddScriptToExecuteOnDocumentCreated(&HSTRING::from(BRIDGE), &added)?
        };
        Ok(this)
    }

    fn lock_down(&self, dev: bool) -> WinResult<()> {
        unsafe {
            let settings = self.view.Settings()?;
            settings.SetAreDevToolsEnabled(dev)?;
            settings.SetAreDefaultContextMenusEnabled(dev)?;
            settings.SetIsStatusBarEnabled(false)?;
            settings.SetIsZoomControlEnabled(false)?;
            settings.SetAreHostObjectsAllowed(false)?;
            settings.SetIsBuiltInErrorPageEnabled(false)?;
            // Reload, print, find and zoom keys; copy and paste stay.
            settings
                .cast::<ICoreWebView2Settings3>()?
                .SetAreBrowserAcceleratorKeysEnabled(dev)?;
            let autofill: ICoreWebView2Settings4 = settings.cast()?;
            autofill.SetIsGeneralAutofillEnabled(false)?;
            autofill.SetIsPasswordAutosaveEnabled(false)?;
            settings
                .cast::<ICoreWebView2Settings5>()?
                .SetIsPinchZoomEnabled(false)?;
            settings
                .cast::<ICoreWebView2Settings6>()?
                .SetIsSwipeNavigationEnabled(false)?;
            settings
                .cast::<ICoreWebView2Settings8>()?
                .SetIsReputationCheckingRequired(false)?;
            // `app-region: drag` in app.css moves the pinned panel.
            settings
                .cast::<ICoreWebView2Settings9>()?
                .SetIsNonClientRegionSupportEnabled(true)?;

            let mut token = 0;
            self.view.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(|_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut uri = PWSTR::null();
                    args.Uri(&mut uri)?;
                    if !is_own_page(&take_pwstr(uri)) {
                        args.SetCancel(true)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            // The pages have no frames, so there is nothing to allow. This keeps the document out; it
            // is the policy that keeps the request from being sent at all.
            self.view.add_FrameNavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(|_, args| {
                    args.map_or(Ok(()), |a| a.SetCancel(true))
                })),
                &mut token,
            )?;
            self.view.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                    args.map_or(Ok(()), |a| a.SetHandled(true))
                })),
                &mut token,
            )?;
            self.view.add_PermissionRequested(
                &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                    args.map_or(Ok(()), |a| a.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY))
                })),
                &mut token,
            )?;
            self.view.cast::<ICoreWebView2_4>()?.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(|_, args| {
                    args.map_or(Ok(()), |a| a.SetCancel(true))
                })),
                &mut token,
            )
        }
    }

    fn serve(
        &self,
        environment: &ICoreWebView2Environment,
        assets: std::rc::Rc<dyn Assets>,
    ) -> WinResult<()> {
        let environment = environment.clone();
        let handler = WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut uri = PWSTR::null();
            unsafe { args.Request()?.Uri(&mut uri)? };
            let uri = take_pwstr(uri);
            let path = uri
                .strip_prefix(ORIGIN)
                .map(|p| p.split(['?', '#']).next().unwrap_or_default());
            let found = path.and_then(|p| Some((p, assets.read(&format!("ui/{p}"))?)));
            let response = match found {
                Some((path, bytes)) => {
                    let headers = format!(
                        "Content-Type: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
                         Content-Security-Policy: {POLICY}",
                        content_type(path)
                    );
                    unsafe {
                        // The stream copies the bytes.
                        let body = SHCreateMemStream(Some(&bytes));
                        environment.CreateWebResourceResponse(
                            body.as_ref(),
                            200,
                            w!("OK"),
                            &HSTRING::from(headers),
                        )?
                    }
                }
                None => unsafe {
                    environment.CreateWebResourceResponse(None, 404, w!("Not Found"), w!(""))?
                },
            };
            unsafe { args.SetResponse(&response) }
        }));
        let mut token = 0;
        unsafe {
            self.view.add_WebResourceRequested(&handler, &mut token)?;
            self.view.AddWebResourceRequestedFilter(
                &HSTRING::from(format!("{ORIGIN}*")),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            )
        }
    }

    fn listen(&self, event: impl Fn(PageEvent) + 'static) -> WinResult<()> {
        let event = std::rc::Rc::new(event);
        let (message, loaded) = (event.clone(), event.clone());
        let mut token = 0;
        unsafe {
            self.view.add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let (mut source, mut json) = (PWSTR::null(), PWSTR::null());
                    args.Source(&mut source)?;
                    if !is_own_page(&take_pwstr(source)) {
                        return Ok(());
                    }
                    args.WebMessageAsJson(&mut json)?;
                    message(PageEvent::Message {
                        json: take_pwstr(json),
                        files: file_paths(&args)?,
                    });
                    Ok(())
                })),
                &mut token,
            )?;
            self.view.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let (mut success, mut status) =
                        (BOOL::default(), COREWEBVIEW2_WEB_ERROR_STATUS::default());
                    args.IsSuccess(&mut success)?;
                    args.WebErrorStatus(&mut status)?;
                    // Cancelled is what `lock_down` does to foreign pages.
                    if !success.as_bool()
                        && status != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
                    {
                        loaded(PageEvent::NotLoaded { status: status.0 });
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            self.view.add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                    args.ProcessFailedKind(&mut kind)?;
                    // Other processes (GPU, network) are restarted by the browser itself.
                    if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                        || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                    {
                        event(PageEvent::Failed { kind: kind.0 });
                    }
                    Ok(())
                })),
                &mut token,
            )
        }
    }

    /// `query` is added to index.html, see src/ui/index.tsx.
    pub fn load(&self, query: &str) -> WinResult<()> {
        unsafe {
            self.view
                .Navigate(&HSTRING::from(format!("{ORIGIN}index.html?{query}")))
        }
    }

    /// A page that is closing may refuse; there is nobody left to tell.
    pub fn send(&self, json: &str) {
        let _ = unsafe { self.view.PostWebMessageAsJson(&HSTRING::from(json)) };
    }

    pub fn set_theme(&self, theme: &Theme) -> WinResult<()> {
        let (r, g, b) = theme.background();
        let scheme = match (theme.choice, theme.dark) {
            (crate::state::ThemeChoice::System, _) => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_AUTO,
            (_, true) => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK,
            (_, false) => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT,
        };
        unsafe {
            // Painted by the browser until the page has content, so nothing flashes white.
            self.controller
                .0
                .cast::<ICoreWebView2Controller2>()?
                .SetDefaultBackgroundColor(COREWEBVIEW2_COLOR {
                    A: 255,
                    R: r,
                    G: g,
                    B: b,
                })?;
            self.view
                .cast::<ICoreWebView2_13>()?
                .Profile()?
                .SetPreferredColorScheme(scheme)
        }
    }

    pub fn set_size(&self, width: i32, height: i32) {
        self.size.set((width, height));
        self.place();
    }

    /// Call when the page has painted. Before that, for a frame or two, the browser shows a grey of
    /// its own that is neither our background nor the page's.
    pub fn reveal(&self) {
        if !self.revealed.replace(true) {
            self.place();
        }
    }

    /// Outside the window until `reveal`: an invisible page would not paint at all.
    fn place(&self) {
        let (width, height) = self.size.get();
        let top = if self.revealed.get() { 0 } else { height };
        let _ = unsafe {
            self.controller.0.SetBounds(RECT {
                left: 0,
                top,
                right: width,
                bottom: top + height,
            })
        };
    }

    /// Hidden pages stop painting, see `visibilitychange`, and give memory back.
    pub fn set_visible(&self, visible: bool) {
        unsafe {
            let _ = self.controller.0.SetIsVisible(visible);
            if let Ok(view) = self.view.cast::<ICoreWebView2_19>() {
                let level = if visible {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                } else {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                };
                let _ = view.SetMemoryUsageTargetLevel(level);
            }
        }
    }

    pub fn focus(&self) {
        let _ = unsafe {
            self.controller
                .0
                .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)
        };
    }

    /// Popups of the page (lists of a `<select>`) need to know where the window went.
    pub fn parent_moved(&self) {
        let _ = unsafe { self.controller.0.NotifyParentWindowPositionChanged() };
    }

    #[cfg(feature = "testing")]
    pub fn devtools(
        &self,
        method: &str,
        params: &str,
        done: impl FnOnce(WinResult<String>) + 'static,
    ) -> WinResult<()> {
        let handler = webview2_com::CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
            move |status, json| {
                done(status.map(|()| json));
                Ok(())
            },
        ));
        unsafe {
            self.view.CallDevToolsProtocolMethod(
                &HSTRING::from(method),
                &HSTRING::from(params),
                &handler,
            )
        }
    }
}

fn is_own_page(url: &str) -> bool {
    url.strip_prefix(ORIGIN)
        .is_some_and(|rest| rest.split(['?', '#']).next() == Some("index.html"))
}

/// Absolute paths of the `File` objects the page attached, '' for an object that has none.
fn file_paths(args: &ICoreWebView2WebMessageReceivedEventArgs) -> WinResult<Vec<String>> {
    let path_of = |object: IUnknown| -> WinResult<String> {
        let mut path = PWSTR::null();
        unsafe { object.cast::<ICoreWebView2File>()?.Path(&mut path)? };
        Ok(take_pwstr(path))
    };
    unsafe {
        // Null when nothing was attached, which the bindings report as an error.
        let Ok(objects) = args
            .cast::<ICoreWebView2WebMessageReceivedEventArgs2>()?
            .AdditionalObjects()
        else {
            return Ok(Vec::new());
        };
        let mut count = 0;
        objects.Count(&mut count)?;
        Ok((0..count)
            .map(|i| {
                objects
                    .GetValueAtIndex(i)
                    .and_then(path_of)
                    .unwrap_or_default()
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_allows_what_the_page_allows() {
        let page = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../src/ui/index.html");
        let html = std::fs::read_to_string(page).unwrap_or_default();
        let own = POLICY.trim_end_matches("; frame-ancestors 'none'");
        assert!(html.contains(&format!("content=\"{own}\"")), "{own}");
    }

    #[test]
    fn only_our_own_page_may_talk_to_us() {
        for good in [
            "https://farscreen.localhost/index.html",
            "https://farscreen.localhost/index.html?window=settings#x",
        ] {
            assert!(is_own_page(good));
        }
        for bad in [
            "https://farscreen.localhost/other.html",
            "https://farscreen.localhost.evil.example/index.html",
            "http://farscreen.localhost/index.html",
            "https://farscreen.localhost:1/index.html",
            "about:blank",
            "",
        ] {
            assert!(!is_own_page(bad), "{bad}");
        }
    }
}
