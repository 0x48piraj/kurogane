//! Focused-field reports from the renderer.
//!
//! The renderer tells the browser what the focused field takes and where a
//! field of the main frame sits. An offscreen browser hears them as its
//! [`InputPurpose`] and [`ImeArea`](super::OffscreenEvent::ImeArea).

use std::cell::RefCell;
use std::collections::HashMap;

use tanso::*;

use super::OffscreenClient;
use super::events::{InputPurpose, OffscreenEvent};
use super::frame::PixelRect;
use super::paint::PainterKey;

thread_local! {
    /// CEF's identifier of the frame each offscreen browser's purpose came
    /// from. Only CEF's UI thread has any.
    static OWNERS: RefCell<HashMap<PainterKey, String>> = RefCell::new(HashMap::new());
}

/// Process message of a focused field from the renderer. It holds the
/// purpose's number followed by the field's bounds in device pixels for a
/// field of the main frame.
pub(crate) const FOCUSED_FIELD: &str = "kurogane-focused-field";

/// Purposes by their number in the message.
const PURPOSES: [InputPurpose; 8] = [
    InputPurpose::None,
    InputPurpose::Text,
    InputPurpose::Password,
    InputPurpose::Email,
    InputPurpose::Number,
    InputPurpose::Url,
    InputPurpose::Tel,
    InputPurpose::Search,
];

/// Returns what `node` takes. A text field goes by its `type`. A text area or
/// editable element is Text; any other node is None.
fn purpose_of(node: Option<&Domnode>) -> InputPurpose {
    let Some(node) = node.filter(|node| node.is_editable() != 0) else {
        return InputPurpose::None;
    };
    let tag = CefString::from(&node.element_tag_name()).to_string();
    if !tag.eq_ignore_ascii_case("input") {
        return InputPurpose::Text;
    }
    let kind = CefString::from(&node.element_attribute(&CefString::from("type"))).to_string();
    match kind.to_ascii_lowercase().as_str() {
        "password" => InputPurpose::Password,
        "email" => InputPurpose::Email,
        "number" => InputPurpose::Number,
        "url" => InputPurpose::Url,
        "tel" => InputPurpose::Tel,
        "search" => InputPurpose::Search,
        _ => InputPurpose::Text,
    }
}

/// Returns the message reporting `node` as the focused node. The message holds
/// its bounds when it is a field of the main frame (`in_main_frame`). Renderer
/// side.
pub(crate) fn report(in_main_frame: bool, node: Option<&Domnode>) -> Option<ProcessMessage> {
    let purpose = purpose_of(node);
    let message = process_message_create(&CefString::from(FOCUSED_FIELD))?;
    let args = message.argument_list()?;
    let number = PURPOSES
        .iter()
        .position(|&known| known == purpose)
        .unwrap_or(0);
    args.set_int(0, number as i32);
    if let Some(node) = node.filter(|_| in_main_frame && purpose != InputPurpose::None) {
        let bounds = node.element_bounds();
        for (index, value) in [bounds.x, bounds.y, bounds.width, bounds.height]
            .into_iter()
            .enumerate()
        {
            args.set_int(index + 1, value);
        }
    }
    Some(message)
}

/// Queues the purpose and area a focused-field `message` of `frame` in
/// `browser` reports for `offscreen`. Returns whether `message` was one.
/// Browser side; the renderer's numbers are checked rather than trusted.
pub(crate) fn take(
    offscreen: &OffscreenClient,
    browser: &Browser,
    frame: &Frame,
    message: &ProcessMessage,
) -> bool {
    if !is_report(message) {
        return false;
    }
    let Some(args) = message.argument_list() else {
        return true;
    };
    let number = usize::try_from(args.int(0)).unwrap_or(0);
    let purpose = PURPOSES.get(number).copied().unwrap_or(InputPurpose::None);
    if !stands(offscreen.key, browser, frame, purpose) {
        return true;
    }
    offscreen.push(OffscreenEvent::InputPurpose(purpose));
    let field = (args.size() == 5 && purpose != InputPurpose::None).then(|| {
        let rect = Rect {
            x: args.int(1),
            y: args.int(2),
            width: args.int(3),
            height: args.int(4),
        };
        PixelRect::from_cef(&rect)
    });
    offscreen.shared.set_ime_field(field);
    if let Some(area) = field {
        offscreen.push(OffscreenEvent::ImeArea(area));
    }
    true
}

/// Returns whether `frame`'s report of `purpose` stands for the browser of
/// `key` in `browser`. A move of the focus between frames reports from both in
/// either order. A field's purpose holds until its own frame reports none or
/// leaves the browser.
fn stands(key: PainterKey, browser: &Browser, frame: &Frame, purpose: InputPurpose) -> bool {
    let id = CefString::from(&frame.identifier()).to_string();
    if purpose != InputPurpose::None {
        OWNERS.with_borrow_mut(|owners| owners.insert(key, id));
        return true;
    }
    let owner = OWNERS.with_borrow(|owners| owners.get(&key).cloned());
    let elsewhere = owner.is_some_and(|owner| owner != id && in_browser(browser, &owner));
    if !elsewhere {
        OWNERS.with_borrow_mut(|owners| owners.remove(&key));
    }
    !elsewhere
}

/// Returns whether the frame CEF identifies as `id` is still in `browser`.
fn in_browser(browser: &Browser, id: &str) -> bool {
    browser
        .frame_by_identifier(&CefString::from(id))
        .is_some_and(|frame| frame.is_valid() != 0)
}

/// Forgets the closed browser of `key`.
pub(crate) fn forget(key: PainterKey) {
    OWNERS.with_borrow_mut(|owners| owners.remove(&key));
}

/// Clears the focused field of `offscreen` when its owning `frame` has gone.
pub(crate) fn frame_gone(offscreen: &OffscreenClient, frame: &Frame) {
    let id = CefString::from(&frame.identifier()).to_string();
    let owned = OWNERS.with_borrow_mut(|owners| {
        let ours = owners.get(&offscreen.key).is_some_and(|owner| owner == &id);
        if ours {
            owners.remove(&offscreen.key);
        }
        ours
    });
    if owned {
        offscreen.shared.set_ime_field(None);
        offscreen.push(OffscreenEvent::InputPurpose(InputPurpose::None));
    }
}

/// Returns whether `message` is a focused-field report.
pub(crate) fn is_report(message: &ProcessMessage) -> bool {
    CefString::from(&message.name()).to_string() == FOCUSED_FIELD
}
