//! Hand-written declarations: TIS, UCKeyTranslate, LMGetKbdType, secure input (slice S4).
//!
//! The Text Input Source (TIS) functions must be called on the main thread.

use std::ffi::c_void;

use objc2_core_foundation::{CFArray, CFDictionary, CFString, CFType};

/// `UCKeyboardLayout`, the content of `kTISPropertyUnicodeKeyLayoutData`.
#[repr(C)]
pub struct UCKeyboardLayout {
    _opaque: [u8; 0],
}

/// `kUCKeyActionDown`.
pub const KEY_ACTION_DOWN: u16 = 0;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    pub static kTISPropertyInputSourceID: &'static CFString;
    pub static kTISPropertyLocalizedName: &'static CFString;
    pub static kTISPropertyUnicodeKeyLayoutData: &'static CFString;
    pub static kTISPropertyInputSourceIsSelectCapable: &'static CFString;
    /// Distributed notification: the current input source changed.
    pub static kTISNotifySelectedKeyboardInputSourceChanged: &'static CFString;
    /// Distributed notification: the list of enabled input sources changed.
    pub static kTISNotifyEnabledKeyboardInputSourcesChanged: &'static CFString;

    /// Follows the Create rule; the elements are `TISInputSourceRef`.
    pub fn TISCreateInputSourceList(
        properties: Option<&CFDictionary>,
        include_all_installed: u8,
    ) -> Option<std::ptr::NonNull<CFArray>>;
    /// Follows the Create rule.
    pub fn TISCopyCurrentKeyboardInputSource() -> Option<std::ptr::NonNull<CFType>>;
    /// Follows the Get rule; the type of the value depends on the key.
    pub fn TISGetInputSourceProperty(source: &CFType, key: &CFString) -> *const c_void;
    pub fn TISSelectInputSource(source: &CFType) -> i32;

    pub fn LMGetKbdType() -> u8;
    pub fn IsSecureEventInputEnabled() -> u8;
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    pub fn UCKeyTranslate(
        key_layout: *const UCKeyboardLayout,
        virtual_key_code: u16,
        key_action: u16,
        modifier_key_state: u32,
        keyboard_type: u32,
        key_translate_options: u32,
        dead_key_state: *mut u32,
        max_string_length: usize,
        actual_string_length: *mut usize,
        unicode_string: *mut u16,
    ) -> i32;
}

/// True while some application hides key presses (password fields, `sudo`).
pub fn secure_input_enabled() -> bool {
    // SAFETY: no arguments, callable from any thread.
    unsafe { IsSecureEventInputEnabled() != 0 }
}
