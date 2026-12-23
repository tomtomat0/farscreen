//! The functions of WebKitGTK that are used here, looked up when the first window opens.
//!
//! Linked in the usual way, WebKitGTK would cost the tray 5 MB of memory for nothing, and a missing
//! library would be a program that does not start. Its objects are GObjects, so signals and
//! properties need no functions of their own.

use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    sync::OnceLock,
};

use gtk::{
    gdk::ffi::GdkRGBA,
    gio::ffi::{GAsyncReadyCallback, GCancellable, GInputStream},
    glib::{
        ffi::{GDestroyNotify, GError, GType, gboolean, gpointer},
        gobject_ffi::GObject,
    },
};

use crate::error::{Result, ShellError};

/// Its name has stayed the same through all versions with this interface.
const LIBRARY: &CStr = c"libwebkit2gtk-4.1.so.0";

pub type UriSchemeCallback = unsafe extern "C" fn(*mut GObject, gpointer);

macro_rules! functions {
    ($($name:ident($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        pub struct WebKit {
            $(pub $name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }

        impl WebKit {
            /// # Safety
            /// `library` is WebKitGTK 4.1, from `dlopen`.
            unsafe fn load(library: *mut c_void) -> Result<Self, String> {
                $(
                    let name = concat!(stringify!($name), "\0");
                    // SAFETY: the name ends with zero. This also finds functions of the libraries
                    // that WebKitGTK needs itself.
                    let $name = unsafe { libc::dlsym(library, name.as_ptr().cast()) };
                    if $name.is_null() {
                        return Err(format!("{} is missing", stringify!($name)));
                    }
                )*
                // SAFETY: the types below are those of the headers of WebKitGTK 2.36 and libsoup 3.
                Ok(unsafe {
                    Self {
                        $($name: std::mem::transmute::<
                            *mut c_void,
                            unsafe extern "C" fn($($arg),*) $(-> $ret)?,
                        >($name),)*
                    }
                })
            }
        }
    };
}

functions! {
    webkit_get_major_version() -> c_uint;
    webkit_get_minor_version() -> c_uint;
    webkit_website_data_manager_new_ephemeral() -> *mut GObject;
    webkit_web_context_new_with_website_data_manager(*mut GObject) -> *mut GObject;
    webkit_web_context_set_cache_model(*mut GObject, c_int);
    webkit_web_context_register_uri_scheme(*mut GObject, *const c_char, UriSchemeCallback, gpointer, GDestroyNotify);
    webkit_web_context_get_security_manager(*mut GObject) -> *mut GObject;
    webkit_security_manager_register_uri_scheme_as_secure(*mut GObject, *const c_char);
    webkit_uri_scheme_request_get_uri(*mut GObject) -> *const c_char;
    webkit_uri_scheme_request_finish_with_response(*mut GObject, *mut GObject);
    webkit_uri_scheme_request_finish_error(*mut GObject, *mut GError);
    webkit_uri_scheme_response_new(*mut GInputStream, i64) -> *mut GObject;
    webkit_uri_scheme_response_set_status(*mut GObject, c_uint, *const c_char);
    webkit_uri_scheme_response_set_content_type(*mut GObject, *const c_char);
    webkit_uri_scheme_response_set_http_headers(*mut GObject, *mut c_void);
    soup_message_headers_new(c_int) -> *mut c_void;
    soup_message_headers_append(*mut c_void, *const c_char, *const c_char);
    webkit_user_content_manager_new() -> *mut GObject;
    webkit_user_content_manager_register_script_message_handler(*mut GObject, *const c_char) -> gboolean;
    webkit_user_content_manager_add_script(*mut GObject, *mut c_void);
    webkit_user_script_new(*const c_char, c_int, c_int, *const *const c_char, *const *const c_char) -> *mut c_void;
    webkit_user_script_unref(*mut c_void);
    webkit_javascript_result_get_js_value(*mut c_void) -> *mut GObject;
    webkit_web_view_get_type() -> GType;
    webkit_web_view_get_settings(*mut GObject) -> *mut GObject;
    webkit_web_view_get_uri(*mut GObject) -> *const c_char;
    webkit_web_view_load_uri(*mut GObject, *const c_char);
    webkit_web_view_run_javascript(*mut GObject, *const c_char, *mut GCancellable, GAsyncReadyCallback, gpointer);
    webkit_web_view_run_javascript_finish(*mut GObject, *mut c_void, *mut *mut GError) -> *mut c_void;
    webkit_javascript_result_unref(*mut c_void);
    webkit_web_view_set_background_color(*mut GObject, *const GdkRGBA);
    webkit_navigation_policy_decision_get_navigation_action(*mut GObject) -> *mut c_void;
    webkit_navigation_action_get_request(*mut c_void) -> *mut GObject;
    webkit_uri_request_get_uri(*mut GObject) -> *const c_char;
    webkit_response_policy_decision_is_mime_type_supported(*mut GObject) -> gboolean;
    webkit_policy_decision_use(*mut GObject);
    webkit_policy_decision_ignore(*mut GObject);
    webkit_permission_request_deny(*mut GObject);
    webkit_download_cancel(*mut GObject);
    jsc_value_to_string(*mut GObject) -> *mut c_char;
}

/// Loads it at the first call; it stays for the rest of the run, as GObject types cannot go again.
pub fn webkit() -> Result<&'static WebKit> {
    static FOUND: OnceLock<Result<WebKit, String>> = OnceLock::new();
    let found = FOUND.get_or_init(|| {
        // SAFETY: a constant name; `dlerror` belongs to the failed call right before it.
        unsafe {
            let library = libc::dlopen(LIBRARY.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if library.is_null() {
                let why = libc::dlerror();
                return Err(if why.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(why).to_string_lossy().into_owned()
                });
            }
            let loaded = WebKit::load(library)?;
            tracing::info!(
                "WebKitGTK {}.{}",
                (loaded.webkit_get_major_version)(),
                (loaded.webkit_get_minor_version)()
            );
            Ok(loaded)
        }
    });
    found.as_ref().map_err(|why| {
        ShellError::system(
            "WebKitGTK 4.1, which draws the windows, is missing or too old",
            why,
        )
    })
}
