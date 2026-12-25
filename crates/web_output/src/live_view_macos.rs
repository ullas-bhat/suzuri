use crate::{
    PageEvent,
    page::{Colors, Page},
};
use anyhow::Result;
use block2::{Block, DynBlock};
use futures::channel::mpsc::UnboundedSender;
use gpui::{App, Hsla, IntoElement, NativeView, Window};
use objc2::{
    DefinedClass as _, MainThreadMarker, MainThreadOnly, class, define_class,
    msg_send,
    rc::{Allocated, Retained},
    runtime::{AnyObject, NSObject},
};
use objc2_foundation::{
    NSData, NSDictionary, NSError, NSNumber, NSPoint, NSRect, NSSize, NSString, NSURL,
};
use std::{
    cell::OnceCell,
    ptr::{self, NonNull},
};
use util::ResultExt as _;

#[link(name = "WebKit", kind = "framework")]
unsafe extern "C" {}

/// The scheme of the pages' addresses. A page needs a real address, rather than being
/// loaded from a string, to load other files with it.
const SCHEME: &str = "suzuri-output";
const PAGE_URL: &str = "suzuri-output://notebook/";
const MESSAGE_HANDLER: &str = "suzuri";

/// `WKNavigationTypeLinkActivated`
const LINK_ACTIVATED: isize = 0;
/// `WKNavigationActionPolicyCancel` and `WKNavigationActionPolicyAllow`
const CANCEL: isize = 0;
const ALLOW: isize = 1;

pub struct LiveView {
    native_view: NativeView,
    web_view: Retained<AnyObject>,
    /// The web view holds its delegates weakly.
    _delegate: Retained<Delegate>,
}

struct DelegateState {
    page: Page,
    events: UnboundedSender<PageEvent>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and `Delegate` does not
    // implement `Drop`. The methods have the signatures of `WKScriptMessageHandler`,
    // `WKNavigationDelegate`, `WKUIDelegate` and `WKURLSchemeHandler`, which WebKit
    // calls on the main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SuzuriWebOutputDelegate"]
    #[ivars = DelegateState]
    struct Delegate;

    impl Delegate {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive_message(&self, _controller: &AnyObject, message: &AnyObject) {
            // SAFETY: `message` is a `WKScriptMessage`, whose body can be any object.
            let body: Option<Retained<AnyObject>> = unsafe { msg_send![message, body] };
            let Some(body) = body.and_then(|body| body.downcast::<NSString>().ok()) else {
                return;
            };
            if let Some(event) = serde_json::from_str(&body.to_string()).log_err() {
                self.send(event);
            }
        }

        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_policy(
            &self,
            _web_view: &AnyObject,
            action: &AnyObject,
            decide: &DynBlock<dyn Fn(isize)>,
        ) {
            // SAFETY: `action` is a `WKNavigationAction`.
            let (kind, frame): (isize, Option<Retained<AnyObject>>) =
                unsafe { (msg_send![action, navigationType], msg_send![action, targetFrame]) };
            // SAFETY: `frame` is a `WKFrameInfo`.
            let in_page = frame.is_some_and(|frame| unsafe {
                let is_main_frame: bool = msg_send![&*frame, isMainFrame];
                !is_main_frame
            });
            let url = navigation_url(action).unwrap_or_default();
            if in_page || url.starts_with(PAGE_URL) || url.starts_with("about:") {
                decide.call((ALLOW,));
                return;
            }
            // The output stays what it is, and its links open in the browser.
            decide.call((CANCEL,));
            if kind == LINK_ACTIVATED
                && ["https://", "http://", "mailto:"]
                    .iter()
                    .any(|scheme| url.starts_with(scheme))
            {
                self.send(PageEvent::OpenUrl(url));
            }
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn process_did_terminate(&self, _web_view: &AnyObject) {
            self.send(PageEvent::ProcessEnded);
        }

        #[unsafe(method(webView:startURLSchemeTask:))]
        fn start_task(&self, _web_view: &AnyObject, task: &AnyObject) {
            // SAFETY: `task` is a `WKURLSchemeTask`. Answering it before returning
            // means it can't have been stopped, after which it must not be answered.
            unsafe {
                let request: Retained<AnyObject> = msg_send![task, request];
                let url: Option<Retained<NSURL>> = msg_send![&*request, URL];
                let Some(url) = url else {
                    return;
                };
                let address = url
                    .absoluteString()
                    .map(|address| address.to_string())
                    .unwrap_or_default();
                let path = address
                    .strip_prefix(PAGE_URL)
                    .unwrap_or_default()
                    .split(['?', '#'])
                    .next()
                    .unwrap_or_default();
                let response = self.ivars().page.respond(&format!("/{path}"));
                let (status, content_type, body) = match response {
                    Some(response) => (200, response.content_type, response.body),
                    None => (404, "text/plain", Vec::new()),
                };
                let headers = NSDictionary::from_slices(
                    &[&*NSString::from_str("Content-Type")],
                    &[&*NSString::from_str(content_type)],
                );
                let response: Allocated<AnyObject> = msg_send![class!(NSHTTPURLResponse), alloc];
                let response: Retained<AnyObject> = msg_send![
                    response,
                    initWithURL: &*url,
                    statusCode: status as isize,
                    HTTPVersion: &*NSString::from_str("HTTP/1.1"),
                    headerFields: &*headers
                ];
                let _: () = msg_send![task, didReceiveResponse: &*response];
                let _: () = msg_send![task, didReceiveData: &*NSData::from_vec(body)];
                let _: () = msg_send![task, didFinish];
            }
        }

        #[unsafe(method(webView:stopURLSchemeTask:))]
        fn stop_task(&self, _web_view: &AnyObject, _task: &AnyObject) {}
    }
);

impl Delegate {
    fn new(state: DelegateState, main_thread: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(main_thread).set_ivars(state);
        // SAFETY: `NSObject`'s `init` has this signature.
        unsafe { msg_send![super(this), init] }
    }

    fn send(&self, event: PageEvent) {
        // Nothing receives events once the output is gone, just before its web view.
        self.ivars().events.unbounded_send(event).ok();
    }
}

fn navigation_url(action: &AnyObject) -> Option<String> {
    // SAFETY: `action` is a `WKNavigationAction`, whose request is an `NSURLRequest`.
    let url: Option<Retained<NSURL>> = unsafe {
        let request: Retained<AnyObject> = msg_send![action, request];
        msg_send![&*request, URL]
    };
    Some(url?.absoluteString()?.to_string())
}

/// Web views can only be made on the main thread, which tests don't run on.
pub fn can_create() -> bool {
    MainThreadMarker::new().is_some()
}

/// Where pages keep cookies and downloaded libraries until Suzuri quits. Outputs
/// share it, so that each doesn't download the same library again.
fn data_store() -> Retained<AnyObject> {
    thread_local! {
        static DATA_STORE: OnceCell<Retained<AnyObject>> = const { OnceCell::new() };
    }
    DATA_STORE.with(|store| {
        store
            // SAFETY: The class method takes nothing and returns a data store.
            .get_or_init(|| unsafe {
                msg_send![class!(WKWebsiteDataStore), nonPersistentDataStore]
            })
            .clone()
    })
}

impl LiveView {
    pub fn new(
        page: Page,
        events: UnboundedSender<PageEvent>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Self> {
        let main_thread =
            MainThreadMarker::new().ok_or_else(|| anyhow::anyhow!("not on the main thread"))?;
        let delegate = Delegate::new(DelegateState { page, events }, main_thread);
        // SAFETY: These are the documented signatures of the WebKit classes linked
        // above, called on the main thread. The new web view is in no view hierarchy,
        // and nothing but GPUI moves it afterwards.
        let (native_view, web_view) = unsafe {
            let configuration: Retained<AnyObject> =
                msg_send![class!(WKWebViewConfiguration), new];
            let _: () = msg_send![&*configuration, setWebsiteDataStore: &*data_store()];
            let _: () = msg_send![
                &*configuration,
                setURLSchemeHandler: &*delegate,
                forURLScheme: &*NSString::from_str(SCHEME)
            ];
            let preferences: Retained<AnyObject> = msg_send![&*configuration, preferences];
            let _: () =
                msg_send![&*preferences, setJavaScriptCanOpenWindowsAutomatically: false];

            let controller: Retained<AnyObject> =
                msg_send![&*configuration, userContentController];
            const AT_DOCUMENT_START: isize = 0;
            let script: Allocated<AnyObject> = msg_send![class!(WKUserScript), alloc];
            let script: Retained<AnyObject> = msg_send![
                script,
                initWithSource: &*NSString::from_str(include_str!("page.js")),
                injectionTime: AT_DOCUMENT_START,
                forMainFrameOnly: false
            ];
            let _: () = msg_send![&*controller, addUserScript: &*script];
            let _: () = msg_send![
                &*controller,
                addScriptMessageHandler: &*delegate,
                name: &*NSString::from_str(MESSAGE_HANDLER)
            ];

            let frame = NSRect::new(NSPoint::new(0., 0.), NSSize::new(600., 400.));
            let web_view: Allocated<AnyObject> = msg_send![class!(WKWebView), alloc];
            let web_view: Retained<AnyObject> =
                msg_send![web_view, initWithFrame: frame, configuration: &*configuration];
            let _: () = msg_send![&*web_view, setNavigationDelegate: &*delegate];
            // Shows GPUI's background, rather than white, until the page has drawn.
            let _: () = msg_send![
                &*web_view,
                setValue: &*NSNumber::new_bool(false),
                forKey: &*NSString::from_str("drawsBackground")
            ];

            let native_view = NativeView::new(NonNull::from(&*web_view).cast(), window, cx)?;
            if let Some(url) = NSURL::URLWithString(&NSString::from_str(PAGE_URL)) {
                let request: Retained<AnyObject> =
                    msg_send![class!(NSURLRequest), requestWithURL: &*url];
                let _: Option<Retained<AnyObject>> = msg_send![&*web_view, loadRequest: &*request];
            }
            (native_view, web_view)
        };
        Ok(Self {
            native_view,
            web_view,
            _delegate: delegate,
        })
    }

    pub fn element(&self) -> impl IntoElement + use<> {
        self.native_view.clone()
    }

    pub fn set_background(&self, color: Hsla, cx: &mut App) {
        self.native_view.set_background(color, cx);
    }

    pub fn set_colors(&self, colors: Colors) {
        let script = format!("suzuriSetColors({})", colors.to_json());
        // SAFETY: The web view is live, and rendering happens on the main thread.
        unsafe {
            let _: () = msg_send![
                &*self.web_view,
                evaluateJavaScript: &*NSString::from_str(&script),
                completionHandler: ptr::null::<Block<dyn Fn(*mut AnyObject, *mut NSError)>>()
            ];
        }
    }
}

impl Drop for LiveView {
    fn drop(&mut self) {
        // SAFETY: The web view is live, and entities are dropped on the main thread.
        // Its content controller would otherwise keep the delegate, and the page with
        // it, for as long as WebKit keeps the controller.
        unsafe {
            let _: () = msg_send![&*self.web_view, stopLoading];
            let configuration: Retained<AnyObject> = msg_send![&*self.web_view, configuration];
            let controller: Retained<AnyObject> =
                msg_send![&*configuration, userContentController];
            let _: () = msg_send![&*controller, removeAllScriptMessageHandlers];
        }
    }
}
