//! File drags belong to the backend status button, not the WebView's package
//! drop target. No pasteboard data or AppKit objects escape the drag callback.
use std::path::{Component, PathBuf};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{ClassType, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSAutoresizingMaskOptions, NSDragOperation, NSDraggingDestination, NSDraggingInfo, NSEventType,
    NSPasteboardItem, NSPasteboardTypeFileURL, NSStatusBarButton, NSView,
};
use objc2_foundation::{NSArray, NSObjectProtocol, NSPoint, NSPointInRect, NSString, NSURL, ns_string};

fn file_type() -> &'static NSString {
    // SAFETY: the exported AppKit file URL type is a process-lifetime constant.
    unsafe { NSPasteboardTypeFileURL }
}

fn file_path(item: &NSPasteboardItem) -> Option<PathBuf> {
    let types = item.types();
    if !types.containsObject(file_type())
        || types.containsObject(ns_string!("com.apple.pasteboard.promised-file-url"))
        || types.containsObject(ns_string!("com.apple.NSFilePromiseItemMetaData"))
        || types.containsObject(ns_string!("com.apple.pasteboard.NSFilePromiseID"))
        || types.containsObject(ns_string!("NSFilesPromisePboardType"))
        || types.containsObject(ns_string!("NSPromiseContentsPboardType"))
    {
        return None;
    }
    let value = item.stringForType(file_type())?;
    // A local path can grow threefold when percent-encoded. Bound untrusted
    // pasteboard strings before handing them to the URL parser.
    if value.len() > 3 * libc::PATH_MAX as usize + 32 {
        return None;
    }
    let url = NSURL::URLWithString(&value)?;
    if !url.isFileURL()
        || url
            .host()
            .is_some_and(|host| !host.is_empty() && !host.to_string().eq_ignore_ascii_case("localhost"))
        || url.port().is_some()
        || url.user().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    // Finder also emits file:///.file/id=... references. Resolve those while
    // the drag is active, but leave filesystem checks to the staging worker.
    let path = PathBuf::from(url.filePathURL()?.path()?.to_string());
    (path.is_absolute()
        && path.file_name().is_some()
        && !path.as_os_str().as_encoded_bytes().contains(&0)
        && !path.components().any(|part| part == Component::ParentDir))
    .then_some(path)
}

fn selection(items: &NSArray<NSPasteboardItem>) -> Option<Vec<PathBuf>> {
    // Reject a mixed drag as a unit, including promised files and plain text.
    if !(1..=64).contains(&items.count()) {
        return None;
    }
    items.iter().map(|item| file_path(&item)).collect()
}

fn operation(sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
    // Never acknowledge MOVE, or feed one of Oink's remote proxy drags back
    // into the local sender. Registration filters for public.file-url, so
    // hovering does not render any drag provider's data.
    if sender.draggingSourceOperationMask().contains(NSDragOperation::Copy) && sender.draggingSource().is_none() {
        NSDragOperation::Copy
    } else {
        NSDragOperation::None
    }
}

fn button_event(kind: NSEventType) -> bool {
    matches!(
        kind,
        NSEventType::LeftMouseDown
            | NSEventType::LeftMouseUp
            | NSEventType::RightMouseDown
            | NSEventType::RightMouseUp
            | NSEventType::OtherMouseDown
            | NSEventType::OtherMouseUp
    )
}

fn perform_drop(sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
    if operation(sender) != NSDragOperation::Copy {
        return false;
    }
    let Some(items) = sender.draggingPasteboard().pasteboardItems() else {
        return false;
    };
    let Some(paths) = selection(&items) else { return false };
    std::thread::Builder::new()
        .spawn(move || {
            if crate::direct_drop::stage_paths(paths).is_err() {
                tracing::warn!("Oink Drop could not stage the status bar selection");
            }
        })
        .is_ok()
}

define_class!(
    // SAFETY: this is a stateless NSView, used only on AppKit's main thread.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "OinkStatusDropTarget"]
    struct DropTarget;

    unsafe impl NSObjectProtocol for DropTarget {}
    impl DropTarget {
        // Returning nil unconditionally could also hide the drag destination.
        // Pass actual button presses through to native click/double-click tracking.
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> Option<&NSView> {
            if !NSPointInRect(point, self.frame())
                || NSApplication::sharedApplication(self.mtm()).currentEvent().is_some_and(|event| button_event(event.r#type()))
            {
                return None;
            }
            Some(self.as_super())
        }
    }
    unsafe impl NSDraggingDestination for DropTarget {
        #[unsafe(method(draggingEntered:))]
        fn entered(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            operation(sender)
        }

        #[unsafe(method(draggingUpdated:))]
        fn updated(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            operation(sender)
        }

        #[unsafe(method(prepareForDragOperation:))]
        fn prepare(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            operation(sender) == NSDragOperation::Copy
        }

        #[unsafe(method(performDragOperation:))]
        fn perform(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            perform_drop(sender)
        }
    }
);

pub(super) fn install(button: &NSStatusBarButton) {
    // SAFETY: designated NSView initializer for this main-thread-only subclass.
    let view: Retained<DropTarget> =
        unsafe { msg_send![DropTarget::alloc(button.mtm()), initWithFrame: button.bounds()] };
    view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    view.registerForDraggedTypes(&NSArray::from_slice(&[file_type()]));
    button.addSubview(&view);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_button_keeps_both_clicks_and_mouse_ups() {
        for kind in [
            NSEventType::LeftMouseDown,
            NSEventType::LeftMouseUp,
            NSEventType::RightMouseDown,
            NSEventType::RightMouseUp,
        ] {
            assert!(button_event(kind));
        }
        assert!(!button_event(NSEventType::LeftMouseDragged));
    }

    #[test]
    fn drag_accepts_only_whole_local_url_selections() {
        // Detached items only: never create a pasteboard or inspect the desktop.
        objc2::rc::autoreleasepool(|_| {
            let item = |value: &str| {
                let item = NSPasteboardItem::new();
                assert!(item.setString_forType(&NSString::from_str(value), file_type()));
                item
            };
            let file = item("file:///sample/-a%20%23%25.txt");
            let folder = item("file:///sample/folder/");
            let paths = selection(&NSArray::from_slice(&[&*file, &*folder])).unwrap();
            assert_eq!(
                paths,
                [PathBuf::from("/sample/-a #%.txt"), PathBuf::from("/sample/folder")]
            );
            for bad in [
                "https://example.invalid/other",
                "file://server/folder",
                "file:///",
                "sample.txt",
            ] {
                assert!(selection(&NSArray::from_slice(&[&*file, &*item(bad)])).is_none());
            }
            let text = NSPasteboardItem::new();
            assert!(text.setString_forType(
                &NSString::from_str("file:///other"),
                &NSString::from_str("public.utf8-plain-text")
            ));
            assert!(selection(&NSArray::from_slice(&[&*file, &*text])).is_none());
            assert!(selection(&NSArray::from_slice(&[&*file; 65])).is_none());
            assert!(file.setString_forType(
                &NSString::from_str("promise"),
                &NSString::from_str("com.apple.pasteboard.promised-file-url")
            ));
            assert!(selection(&NSArray::from_slice(&[&*file])).is_none());
        });
    }
}
