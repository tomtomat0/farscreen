//! WebKitGTK: the context (its processes) and one page per window. Everything here runs on the shell
//! thread.

use std::{
    cell::{Cell, RefCell},
    ffi::{CStr, CString, c_char},
    path::{Path, PathBuf},
    rc::Rc,
};

use gtk::{
    gdk, gio,
    glib::{
        self, Object, Value,
        ffi::{GFALSE, gpointer},
        gobject_ffi::{GObject, g_value_get_boxed, g_value_get_enum},
        translate::{FromGlibPtrFull, FromGlibPtrNone, ToGlibPtr, from_glib},
    },
    prelude::*,
};
use serde::Deserialize;
use serde_json::json;

use self::webkit::webkit;
use super::{BRIDGE, POLICY, PageEvent, is_own_page};
use crate::{
    assets::{Assets, content_type},
    error::{Result, ShellError},
    theme::Theme,
};

mod webkit;

/// Answered by us, in this process. The scheme is registered as secure, which the clipboard needs.
pub const ORIGIN: &str = "farscreen://app/";
const SCHEME: &CStr = c"farscreen";
/// Name of the message handler in host.js.
const HANDLER: &CStr = c"farscreen";
const HOST: &str = include_str!("host.js");

/// The processes behind the pages: one for the network, and one per page. They end after the last
/// page and this are dropped. Nothing is written to disk.
pub struct Context(Object);

impl Context {
    pub fn new(assets: Rc<dyn Assets>) -> Result<Self> {
        let api = webkit()?;
        // SAFETY: calls as in the documentation, on the GTK thread. The box with the assets belongs
        // to the context from here on, which frees it with `forget_assets`.
        unsafe {
            let data: Object = own((api.webkit_website_data_manager_new_ephemeral)());
            let context: Object = own((api.webkit_web_context_new_with_website_data_manager)(
                data.as_ptr(),
            ));
            const NO_CACHE: i32 = 0; // WEBKIT_CACHE_MODEL_DOCUMENT_VIEWER
            (api.webkit_web_context_set_cache_model)(context.as_ptr(), NO_CACHE);
            let assets: *mut Rc<dyn Assets> = Box::into_raw(Box::new(assets));
            (api.webkit_web_context_register_uri_scheme)(
                context.as_ptr(),
                SCHEME.as_ptr(),
                serve,
                assets.cast(),
                Some(forget_assets),
            );
            let security = (api.webkit_web_context_get_security_manager)(context.as_ptr());
            (api.webkit_security_manager_register_uri_scheme_as_secure)(security, SCHEME.as_ptr());
            context.connect_local("download-started", false, move |values| {
                if let Ok(download) = values[1].get::<Object>() {
                    (api.webkit_download_cancel)(download.as_ptr());
                }
                None
            });
            Ok(Self(context))
        }
    }
}

/// Takes over the reference that a `..._new` function returns.
///
/// # Safety
/// `object` is a GObject and its reference is ours.
unsafe fn own(object: *mut GObject) -> Object {
    // SAFETY: see above.
    unsafe { Object::from_glib_full(object) }
}

/// # Safety
/// `text` is null or a string that ends with zero.
unsafe fn text(text: *const c_char) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: see above.
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

unsafe extern "C" fn forget_assets(assets: gpointer) {
    // SAFETY: the box from `Context::new`, freed once.
    drop(unsafe { Box::from_raw(assets.cast::<Rc<dyn Assets>>()) });
}

/// Answers a request for one of our files.
unsafe extern "C" fn serve(request: *mut GObject, assets: gpointer) {
    let Ok(api) = webkit() else { return };
    // SAFETY: WebKit passes the box from `Context::new` and a request that it waits for, and takes
    // references of its own to what it is given.
    unsafe {
        let assets = &*assets.cast::<Rc<dyn Assets>>();
        let uri = text((api.webkit_uri_scheme_request_get_uri)(request));
        let path = uri
            .strip_prefix(ORIGIN)
            .map(|p| p.split(['?', '#']).next().unwrap_or_default());
        let Some((path, bytes)) = path.and_then(|p| Some((p, assets.read(&format!("ui/{p}"))?)))
        else {
            tracing::warn!(uri, "a page asked for something that is not there");
            let error = glib::Error::new(gio::IOErrorEnum::NotFound, "There is no such file.");
            (api.webkit_uri_scheme_request_finish_error)(
                request,
                ToGlibPtr::<*const glib::ffi::GError>::to_glib_none(&error)
                    .0
                    .cast_mut(),
            );
            return;
        };
        let length = bytes.len() as i64;
        let bytes = match bytes {
            std::borrow::Cow::Borrowed(b) => glib::Bytes::from_static(b),
            std::borrow::Cow::Owned(b) => glib::Bytes::from_owned(b),
        };
        let body = gio::MemoryInputStream::from_bytes(&bytes);
        let body: &gio::InputStream = body.upcast_ref();
        let response: Object = own((api.webkit_uri_scheme_response_new)(
            body.to_glib_none().0,
            length,
        ));
        (api.webkit_uri_scheme_response_set_status)(response.as_ptr(), 200, c"OK".as_ptr());
        let kind = CString::new(content_type(path)).unwrap_or_default();
        (api.webkit_uri_scheme_response_set_content_type)(response.as_ptr(), kind.as_ptr());
        const RESPONSE: i32 = 1; // SOUP_MESSAGE_HEADERS_RESPONSE
        let headers = (api.soup_message_headers_new)(RESPONSE);
        let policy = CString::new(POLICY).unwrap_or_default();
        for (name, value) in [
            // Once more, for `nosniff`, which only looks here.
            (c"Content-Type", kind.as_c_str()),
            (c"Cache-Control", c"no-store"),
            (c"X-Content-Type-Options", c"nosniff"),
            (c"Content-Security-Policy", policy.as_c_str()),
        ] {
            (api.soup_message_headers_append)(headers, name.as_ptr(), value.as_ptr());
        }
        // Takes the headers over.
        (api.webkit_uri_scheme_response_set_http_headers)(response.as_ptr(), headers);
        (api.webkit_uri_scheme_request_finish_with_response)(request, response.as_ptr());
    }
}

/// What host.js adds to the messages of bridge.js.
#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum HostMessage {
    /// Names of dropped files.
    Drop { names: Vec<String> },
    /// The mouse went down where the panel can be moved.
    Drag,
    #[serde(other)]
    Other,
}

/// The button that went down last, which a move of the window has to name.
#[derive(Clone, Copy, Default)]
pub struct Press {
    pub button: u32,
    pub at: (f64, f64),
    pub time: u32,
}

/// The web content of one window. The page and its process end on drop.
pub struct WebView {
    widget: gtk::Widget,
}

impl WebView {
    pub fn new(
        context: &Context,
        theme: &Theme,
        dev: bool,
        event: impl Fn(PageEvent) + 'static,
    ) -> Result<Self> {
        let api = webkit()?;
        // SAFETY (whole function): calls as in the documentation, on the GTK thread, with objects
        // that live until the end of each call.
        let (content, widget) = unsafe {
            let content: Object = own((api.webkit_user_content_manager_new)());
            (api.webkit_user_content_manager_register_script_message_handler)(
                content.as_ptr(),
                HANDLER.as_ptr(),
            );
            let source = CString::new(format!("{HOST};\n{BRIDGE}")).unwrap_or_default();
            const TOP_FRAME: i32 = 1;
            const AT_START: i32 = 0;
            let script = (api.webkit_user_script_new)(
                source.as_ptr(),
                TOP_FRAME,
                AT_START,
                std::ptr::null(),
                std::ptr::null(),
            );
            (api.webkit_user_content_manager_add_script)(content.as_ptr(), script);
            (api.webkit_user_script_unref)(script);
            let view = Object::with_mut_values(
                from_glib((api.webkit_web_view_get_type)()),
                &mut [
                    ("web-context", context.0.to_value()),
                    ("user-content-manager", content.to_value()),
                ],
            );
            let widget = view
                .downcast::<gtk::Widget>()
                .map_err(|_| ShellError::system("WebKitGTK", "made something that is no widget"))?;
            (content, widget)
        };
        let this = Self { widget };
        this.set_theme(theme);
        this.lock_down(dev);
        this.listen(&content, Rc::new(event));
        Ok(this)
    }

    pub fn widget(&self) -> &gtk::Widget {
        &self.widget
    }

    fn raw(&self) -> *mut GObject {
        self.widget.upcast_ref::<Object>().as_ptr()
    }

    fn lock_down(&self, dev: bool) {
        let Ok(api) = webkit() else { return };
        // SAFETY: the page keeps them for as long as it lives; this adds a reference.
        let settings: Object =
            unsafe { Object::from_glib_none((api.webkit_web_view_get_settings)(self.raw())) };
        // An unknown name would be a panic, and later versions drop some of them.
        let set = |name: &str, value: Value| {
            if settings.find_property(name).is_some() {
                settings.set_property_from_value(name, &value);
            }
        };
        for (name, on) in [
            ("enable-developer-extras", dev),
            ("enable-back-forward-navigation-gestures", false),
            ("enable-html5-database", false),
            ("enable-html5-local-storage", false),
            ("enable-media", false),
            ("enable-media-stream", false),
            ("enable-mediasource", false),
            ("enable-page-cache", false),
            ("enable-webaudio", false),
            ("enable-webgl", false),
            ("enable-webrtc", false),
            ("enable-write-console-messages-to-stdout", dev),
            ("javascript-can-open-windows-automatically", false),
            // For what the page puts there itself, after a click.
            ("javascript-can-access-clipboard", false),
        ] {
            set(name, on.to_value());
        }
        // Drawing without the GPU takes less memory, and works with every driver.
        let drawing = "hardware-acceleration-policy";
        if let Some(never) = settings
            .find_property(drawing)
            .and_then(|p| glib::EnumClass::with_type(p.value_type()))
            .and_then(|kind| kind.to_value_by_nick("never"))
        {
            settings.set_property_from_value(drawing, &never);
        }

        let connect = |signal: &str, answer: fn(&[Value]) -> bool| {
            self.widget
                .connect_local(signal, false, move |values| Some(answer(values).to_value()));
        };
        // Each of these returns true: it is dealt with, and WebKit must not do anything itself.
        connect("decide-policy", |values| {
            decide(values);
            true
        });
        connect("permission-request", |values| {
            if let (Ok(api), Ok(request)) = (webkit(), values[1].get::<Object>()) {
                // SAFETY: a permission request, alive during the call.
                unsafe { (api.webkit_permission_request_deny)(request.as_ptr()) };
            }
            true
        });
        for signal in [
            "enter-fullscreen",
            "print",
            "run-file-chooser",
            "script-dialog",
            "show-notification",
        ] {
            connect(signal, |_| true);
        }
        if !dev {
            connect("context-menu", |_| true);
        }
    }

    fn listen(&self, content: &Object, event: Rc<dyn Fn(PageEvent)>) {
        let press = Rc::new(Cell::new(Press::default()));
        let last_press = press.clone();
        self.widget.connect_button_press_event(move |_, e| {
            last_press.set(Press {
                button: e.button(),
                at: e.root(),
                time: e.time(),
            });
            glib::Propagation::Proceed
        });
        // WebKit tells the page about Meta alone, which is what a page calls Super. The page cannot always
        // see it go down: some desktops keep that press for themselves.
        self.widget.connect_key_press_event(|_, e| {
            if e.state().contains(gdk::ModifierType::SUPER_MASK) {
                let event: *const gdk::ffi::GdkEventKey = e.to_glib_none().0;
                // SAFETY: the event of this signal, which WebKit reads after this on the same thread.
                unsafe { (*event.cast_mut()).state |= gdk::ffi::GDK_META_MASK };
            }
            glib::Propagation::Proceed
        });
        let dropped = Rc::new(RefCell::new(Vec::new()));
        let last_drop = dropped.clone();
        // WebKit asks for the data while the files are still above the window. The page gets their names
        // at once, and where they are only when they are dropped.
        self.widget
            .connect_drag_data_received(move |widget, _, _, _, data, _, _| {
                let uris = data.uris();
                if uris.is_empty() {
                    return;
                }
                let paths: Vec<_> = uris.iter().filter_map(|u| path_of(u)).collect();
                let names: Vec<_> = paths.iter().map(|p| name_of(p)).collect();
                last_drop.replace(paths);
                let message = json!({ "t": "names", "v": names }).to_string();
                run(widget, &tell(&message), None);
            });

        let (message, view) = (event.clone(), self.widget.downgrade());
        content.connect_local("script-message-received::farscreen", false, move |values| {
            let (Ok(api), Some(view)) = (webkit(), view.upgrade()) else {
                return None;
            };
            // SAFETY: the value holds a WebKitJavascriptResult, and the string is ours to free.
            let (source, json) = unsafe {
                let view = view.upcast_ref::<Object>().as_ptr();
                let result = g_value_get_boxed(values[1].to_glib_none().0);
                let value = (api.webkit_javascript_result_get_js_value)(result);
                let json = glib::GString::from_glib_full((api.jsc_value_to_string)(value));
                (text((api.webkit_web_view_get_uri)(view)), json)
            };
            if !is_own_page(&source) {
                return None;
            }
            let files = match serde_json::from_str(&json) {
                Ok(HostMessage::Drag) => {
                    message(PageEvent::Drag(press.get()));
                    return None;
                }
                Ok(HostMessage::Drop { names }) => paths_for(&names, &dropped.take()),
                _ => Vec::new(),
            };
            message(PageEvent::Message {
                json: json.into(),
                files,
            });
            None
        });

        let loaded = event.clone();
        self.widget
            .connect_local("load-failed", false, move |values| {
                // Interrupted or cancelled is what `decide` does to foreign pages.
                const STOPPED: [(&str, i32); 2] =
                    [("WebKitPolicyError", 102), ("WebKitNetworkError", 302)];
                if let Ok(error) = values[3].get::<glib::Error>() {
                    // SAFETY: a GError, alive during the call.
                    let code = unsafe {
                        (*ToGlibPtr::<*const glib::ffi::GError>::to_glib_none(&error).0).code
                    };
                    let domain = error.domain();
                    if !STOPPED.contains(&(domain.as_str(), code)) {
                        tracing::warn!(%error, "a page was not loaded");
                        loaded(PageEvent::NotLoaded { status: code });
                    }
                }
                Some(true.to_value())
            });
        self.widget
            .connect_local("web-process-terminated", false, move |values| {
                // SAFETY: the value holds an enum: crashed, too much memory, or ended by us.
                let kind = unsafe { g_value_get_enum(values[1].to_glib_none().0) };
                event(PageEvent::Failed { kind });
                None
            });
    }

    /// `query` is added to index.html, see src/ui/index.tsx.
    pub fn load(&self, query: &str) -> Result<()> {
        let address = CString::new(format!("{ORIGIN}index.html?{query}")).unwrap_or_default();
        // SAFETY: the address outlives the call.
        unsafe { (webkit()?.webkit_web_view_load_uri)(self.raw(), address.as_ptr()) };
        Ok(())
    }

    /// A page that is closing may refuse; there is nobody left to tell.
    pub fn send(&self, json: &str) {
        run(&self.widget, &tell(json), None);
    }

    pub fn set_theme(&self, theme: &Theme) {
        let (r, g, b) = theme.background();
        let part = |c| f64::from(c) / 255.0;
        // Painted until the page has content, so nothing flashes white.
        let colour = gdk::RGBA::new(part(r), part(g), part(b), 1.0);
        if let Ok(api) = webkit() {
            // SAFETY: the colour outlives the call.
            unsafe {
                (api.webkit_web_view_set_background_color)(self.raw(), colour.to_glib_none().0)
            };
        }
    }

    pub fn set_zoom(&self, zoom: f64) {
        self.widget.set_property("zoom-level", zoom);
    }

    /// WebKitGTK shows the background colour until the page has painted, so nothing was hidden.
    pub fn reveal(&self) {}

    /// WebKitGTK sees by itself whether its window shows, and stops painting without one.
    pub fn set_visible(&self, _: bool) {}

    pub fn focus(&self) {
        self.widget.grab_focus();
    }

    /// Only `Runtime.evaluate`, with an expression whose value can be written as JSON.
    #[cfg(feature = "testing")]
    pub fn devtools(
        &self,
        method: &str,
        params: &str,
        done: impl FnOnce(Result<String, String>) + 'static,
    ) -> Result<()> {
        let params: serde_json::Value = serde_json::from_str(params)?;
        match params["expression"].as_str() {
            Some(expression) if method == "Runtime.evaluate" => run(
                &self.widget,
                &format!("JSON.stringify({{ result: {{ value: ({expression}) }} }})"),
                Some(Box::new(done)),
            ),
            _ => done(Err(format!("WebKitGTK does not know {method}"))),
        }
        Ok(())
    }
}

impl Drop for WebView {
    fn drop(&mut self) {
        // SAFETY: our own widget; nothing uses it afterwards.
        unsafe { self.widget.destroy() };
    }
}

/// A script that hands a message to host.js. JSON is also JavaScript.
fn tell(json: &str) -> String {
    format!("window.__farscreen?.({json})")
}

/// Runs a script in the page, and tells `done` its value as text.
fn run(view: &gtk::Widget, script: &str, done: Option<Done>) {
    // JSON writes a zero as \u0000, so there is none.
    let (Ok(api), Ok(script)) = (webkit(), CString::new(script)) else {
        return;
    };
    let (callback, data): (gio::ffi::GAsyncReadyCallback, gpointer) = match done {
        Some(done) => (Some(script_done), Box::into_raw(Box::new(done)).cast()),
        None => (None, std::ptr::null_mut()),
    };
    // SAFETY: the script outlives the call, and `script_done` frees the box.
    unsafe {
        (api.webkit_web_view_run_javascript)(
            view.upcast_ref::<Object>().as_ptr(),
            script.as_ptr(),
            std::ptr::null_mut(),
            callback,
            data,
        )
    };
}

type Done = Box<dyn FnOnce(Result<String, String>)>;

unsafe extern "C" fn script_done(
    view: *mut GObject,
    result: *mut gio::ffi::GAsyncResult,
    done: gpointer,
) {
    // SAFETY: the box from `run`, taken once; the results are ours to free.
    unsafe {
        let done = Box::from_raw(done.cast::<Done>());
        let Ok(api) = webkit() else { return };
        let mut error = std::ptr::null_mut();
        let value = (api.webkit_web_view_run_javascript_finish)(view, result.cast(), &mut error);
        if value.is_null() {
            return done(Err(glib::Error::from_glib_full(error).to_string()));
        }
        let text = (api.jsc_value_to_string)((api.webkit_javascript_result_get_js_value)(value));
        let text = glib::GString::from_glib_full(text);
        (api.webkit_javascript_result_unref)(value);
        done(Ok(text.into()));
    }
}

/// Lets our own page load and nothing else.
fn decide(values: &[Value]) {
    let (Ok(api), Ok(decision)) = (webkit(), values[1].get::<Object>()) else {
        return;
    };
    // SAFETY: the decision and what belongs to it live during the call, and its type tells which
    // functions apply.
    unsafe {
        const NAVIGATION: i32 = 0;
        const RESPONSE: i32 = 2;
        let decision = decision.as_ptr();
        let allowed = match g_value_get_enum(values[2].to_glib_none().0) {
            NAVIGATION => {
                let action =
                    (api.webkit_navigation_policy_decision_get_navigation_action)(decision);
                let request = (api.webkit_navigation_action_get_request)(action);
                is_own_page(&text((api.webkit_uri_request_get_uri)(request)))
            }
            // Of what was allowed to load; anything that cannot be shown would become a download.
            RESPONSE => {
                (api.webkit_response_policy_decision_is_mime_type_supported)(decision) != GFALSE
            }
            _ => false, // a new window
        };
        if allowed {
            (api.webkit_policy_decision_use)(decision);
        } else {
            (api.webkit_policy_decision_ignore)(decision);
        }
    }
}

/// Of a file on this computer.
fn path_of(uri: &str) -> Option<PathBuf> {
    glib::filename_from_uri(uri).ok().map(|(path, _)| path)
}

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// The absolute path of each file that the page has, '' for one that was not dropped here. The page
/// gets them in the order of the list, but without what WebKit left out.
fn paths_for(names: &[String], dropped: &[PathBuf]) -> Vec<String> {
    let mut rest = dropped.iter();
    names
        .iter()
        .map(|name| {
            let mut from_here = rest.clone();
            let found = from_here.find(|p| name_of(p) == *name);
            if found.is_some() {
                rest = from_here;
            }
            found
                .and_then(|p| p.to_str())
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_page_may_talk_to_us() {
        for good in [
            "farscreen://app/index.html",
            "farscreen://app/index.html?window=settings#x",
        ] {
            assert!(is_own_page(good));
        }
        for bad in [
            "farscreen://app/other.html",
            "farscreen://app.evil.example/index.html",
            "https://app/index.html",
            "farscreen://app:1/index.html",
            "file:///index.html",
            "about:blank",
            "",
        ] {
            assert!(!is_own_page(bad), "{bad}");
        }
    }

    #[test]
    fn dropped_files_are_found_by_name() {
        assert_eq!(
            path_of("file:///home/me/a%20b.mp4"),
            Some("/home/me/a b.mp4".into())
        );
        assert_eq!(path_of("https://example.com/a.mp4"), None);
        let dropped: Vec<PathBuf> = ["/a/one.mp4", "/a/two.mp4", "/b/one.mp4"]
            .map(Into::into)
            .into();
        let paths = |names: &[&str]| {
            let names: Vec<_> = names.iter().map(|n| (*n).to_owned()).collect();
            paths_for(&names, &dropped)
        };
        assert_eq!(
            paths(&["one.mp4", "two.mp4", "one.mp4"]),
            ["/a/one.mp4", "/a/two.mp4", "/b/one.mp4"]
        );
        assert_eq!(paths(&["two.mp4", "other"]), ["/a/two.mp4", ""]);
    }
}
