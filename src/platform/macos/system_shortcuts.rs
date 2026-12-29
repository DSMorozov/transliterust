//! The system's shortcuts that change the input source, as set in System Settings. Read only.

use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSUserDefaults, ns_string};

use crate::core::types::SourceKeys;

/// "Select the previous input source" and "Select next source in input menu".
const ENTRIES: [&str; 2] = ["60", "61"];
const SPACE_CODE: isize = 49;
/// The modifier masks of the preference: Control, and Control with Option.
const CONTROL: isize = 0x4_0000;
const CONTROL_OPTION: isize = 0xC_0000;

/// An entry that cannot be read counts as switched off: the key then forgets the line.
pub fn input_source_keys() -> SourceKeys {
    let mut keys = SourceKeys::default();
    let suite = ns_string!("com.apple.symbolichotkeys");
    let Some(defaults) = NSUserDefaults::initWithSuiteName(NSUserDefaults::alloc(), Some(suite))
    else {
        return keys;
    };
    let all = defaults.objectForKey(ns_string!("AppleSymbolicHotKeys"));
    let Some(all) = all.and_then(dictionary) else {
        return keys;
    };
    for name in ENTRIES {
        if let Some((code, modifiers)) = entry(&all, &NSString::from_str(name)) {
            add(&mut keys, code, modifiers);
        }
    }
    keys
}

fn add(keys: &mut SourceKeys, code: isize, modifiers: isize) {
    if code == SPACE_CODE {
        keys.control_space |= modifiers == CONTROL;
        keys.control_option_space |= modifiers == CONTROL_OPTION;
    }
}

/// Key code and modifiers of a shortcut that is switched on.
fn entry(all: &NSDictionary, name: &NSString) -> Option<(isize, isize)> {
    let entry = dictionary(value(all, name)?)?;
    let enabled = value(&entry, ns_string!("enabled"))?;
    if !enabled.downcast::<NSNumber>().ok()?.boolValue() {
        return None;
    }
    let details = dictionary(value(&entry, ns_string!("value"))?)?;
    let parameters = value(&details, ns_string!("parameters"))?;
    let parameters = parameters.downcast::<NSArray>().ok()?;
    // The character, the key code, the modifiers.
    if parameters.count() < 3 {
        return None;
    }
    let number = |index| {
        let item = parameters.objectAtIndex(index);
        item.downcast::<NSNumber>().ok().map(|n| n.integerValue())
    };
    Some((number(1)?, number(2)?))
}

fn value(of: &NSDictionary, key: &NSString) -> Option<Retained<AnyObject>> {
    of.objectForKey(key)
}

fn dictionary(object: Retained<AnyObject>) -> Option<Retained<NSDictionary>> {
    object.downcast::<NSDictionary>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_space_with_control_or_control_option_counts() {
        let mut keys = SourceKeys::default();
        add(&mut keys, 50, CONTROL);
        add(&mut keys, SPACE_CODE, 0x10_0000);
        assert_eq!(keys, SourceKeys::default());
        add(&mut keys, SPACE_CODE, CONTROL);
        assert!(keys.control_space && !keys.control_option_space);
        add(&mut keys, SPACE_CODE, CONTROL_OPTION);
        assert!(keys.control_option_space);
    }
}
