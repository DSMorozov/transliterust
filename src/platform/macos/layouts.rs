//! Installed system layouts: tables, current, select.
//!
//! Every system call here goes through TIS, which is main thread only. The tables and the
//! current layout are cached, so that other threads never call the system: `reload` and
//! `refresh_current` fill the cache on the main thread, `select` moves itself there.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use arc_swap::ArcSwap;
use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFData, CFDictionary, CFRetained, CFString, CFType,
};

use crate::core::layout_map::{LayoutMap, LayoutPair};
use crate::core::types::{KeyStroke, LayoutId, Mods};
use crate::platform::LayoutProvider;
use crate::platform::macos::ffi;

/// The layout is not known: nothing was loaded, or the current source has no key table.
const UNKNOWN: LayoutId = LayoutId(0);

#[derive(Debug, Default)]
struct Cache {
    /// System identifiers; `LayoutId(n)` is `ids[n - 1]`. Entries are never removed, so a
    /// handle keeps its meaning when the list of layouts changes.
    ids: Vec<String>,
    pair: Option<LayoutPair>,
    /// Names of the enabled layouts outside the pair.
    ignored: Vec<String>,
}

impl Cache {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the index counts the input sources of one Mac, far below u32::MAX"
    )]
    fn id_of(&self, source_id: &str) -> LayoutId {
        self.ids
            .iter()
            .position(|known| known == source_id)
            .map_or(UNKNOWN, |index| LayoutId(index as u32 + 1))
    }

    fn register(&mut self, source_id: &str) -> LayoutId {
        if self.id_of(source_id) == UNKNOWN {
            self.ids.push(source_id.to_owned());
        }
        self.id_of(source_id)
    }

    fn source_of(&self, id: LayoutId) -> Option<&str> {
        let index = (id.0 as usize).checked_sub(1)?;
        self.ids.get(index).map(String::as_str)
    }
}

#[derive(Debug, Default)]
struct Shared {
    cache: ArcSwap<Cache>,
    current: AtomicU32,
}

impl Shared {
    fn refresh_current(&self, _mtm: MainThreadMarker) {
        let id = current_source_id().map_or(UNKNOWN, |source| self.cache.load().id_of(&source));
        self.current.store(id.0, Ordering::Release);
    }

    fn select(&self, _mtm: MainThreadMarker, id: LayoutId) {
        let cache = self.cache.load();
        let Some(source_id) = cache.source_of(id) else {
            log::warn!("select: unknown layout handle {}", id.0);
            return;
        };
        match select_source(source_id) {
            Ok(()) => self.current.store(id.0, Ordering::Release),
            // Not the input source: the line would say which one the user has, and when.
            Err(status) => log::warn!("select: failed with status {status}"),
        }
    }
}

/// Layouts enabled in the system. Empty until `reload` is called. Clones share the cache.
#[derive(Clone, Debug, Default)]
pub struct MacLayouts {
    shared: Arc<Shared>,
}

impl MacLayouts {
    /// Reads the enabled layouts and builds the tables of the pair. Takes tens of
    /// milliseconds: call at start and when the list of layouts changes, never for a key.
    /// `preferred` holds the two system identifiers of the hidden `layoutPair` setting.
    pub fn reload(&self, mtm: MainThreadMarker, preferred: Option<&(String, String)>) {
        let mut cache = Cache {
            ids: self.shared.cache.load().ids.clone(),
            pair: None,
            ignored: Vec::new(),
        };
        let maps = enabled_layouts(mtm, &mut cache);
        let names: Vec<(LayoutId, String)> = maps.iter().map(|m| (m.id, m.name.clone())).collect();
        cache.pair = select_pair(maps, preferred);
        if let Some(pair) = &cache.pair {
            cache.ignored = names
                .into_iter()
                .filter(|(id, _)| pair.get(*id).is_none())
                .map(|(_, name)| name)
                .collect();
        }
        if cache.pair.is_none() {
            log::warn!("no pair of layouts among the enabled ones");
        }
        self.shared.cache.store(Arc::new(cache));
        self.shared.refresh_current(mtm);
    }

    /// Names of the enabled layouts whose words are not converted.
    pub fn ignored(&self) -> Vec<String> {
        self.shared.cache.load().ignored.clone()
    }

    /// Re-reads the current layout; call when the system reports that it changed.
    pub fn refresh_current(&self, mtm: MainThreadMarker) {
        self.shared.refresh_current(mtm);
    }
}

impl LayoutProvider for MacLayouts {
    fn pair(&self) -> Option<LayoutPair> {
        self.shared.cache.load().pair.clone()
    }

    /// Fresh on the main thread; elsewhere the value of the last refresh or selection.
    fn current(&self) -> LayoutId {
        if let Some(mtm) = MainThreadMarker::new() {
            self.shared.refresh_current(mtm);
        }
        LayoutId(self.shared.current.load(Ordering::Acquire))
    }

    fn in_pair(&self, id: LayoutId) -> bool {
        let cache = self.shared.cache.load();
        cache
            .pair
            .as_ref()
            .is_some_and(|pair| pair.get(id).is_some())
    }

    fn other(&self, id: LayoutId) -> Option<LayoutId> {
        let cache = self.shared.cache.load();
        cache.pair.as_ref()?.other(id).map(|map| map.id)
    }

    fn char_for(&self, stroke: &KeyStroke) -> Option<char> {
        let cache = self.shared.cache.load();
        cache
            .pair
            .as_ref()?
            .get(stroke.layout)?
            .char_for(stroke.code, stroke.mods)
    }

    /// Immediate on the main thread, otherwise queued to it.
    fn select(&self, id: LayoutId) {
        match MainThreadMarker::new() {
            Some(mtm) => self.shared.select(mtm, id),
            None => {
                let shared = Arc::clone(&self.shared);
                DispatchQueue::main().exec_async(move || {
                    if let Some(mtm) = MainThreadMarker::new() {
                        shared.select(mtm, id);
                    }
                });
            }
        }
    }
}

/// Script of the letters a layout types; only used to choose the default pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Script {
    Latin,
    Cyrillic,
    Other,
}

fn script_of(map: &LayoutMap) -> Script {
    let (mut latin, mut cyrillic, mut other) = (0, 0, 0);
    for code in key_codes() {
        match map.char_for(code, Mods::default()) {
            Some(c) if !c.is_alphabetic() => {}
            Some('a'..='z' | 'A'..='Z' | '\u{c0}'..='\u{24f}') => latin += 1,
            Some('\u{400}'..='\u{52f}') => cyrillic += 1,
            Some(_) => other += 1,
            None => {}
        }
    }
    if latin > cyrillic && latin > other {
        Script::Latin
    } else if cyrillic > latin && cyrillic > other {
        Script::Cyrillic
    } else {
        Script::Other
    }
}

/// The pair named by `preferred` if both layouts are enabled and differ; otherwise the
/// first Latin and the first Cyrillic layout in the order of the system list; otherwise the
/// only two layouts, whatever their scripts.
fn select_pair(maps: Vec<LayoutMap>, preferred: Option<&(String, String)>) -> Option<LayoutPair> {
    let by_source = |source: &str| maps.iter().find(|m| m.source_id == source);
    let by_script = |script: Script| maps.iter().find(|m| script_of(m) == script);
    let named = preferred
        .filter(|(a, b)| a != b)
        .and_then(|(a, b)| Some((by_source(a)?, by_source(b)?)));
    let (first, second) = named
        .or_else(|| Some((by_script(Script::Latin)?, by_script(Script::Cyrillic)?)))
        .or(match maps.as_slice() {
            [first, second] => Some((first, second)),
            _ => None,
        })?;
    Some(LayoutPair {
        first: first.clone(),
        second: second.clone(),
    })
}

/// Every key that can type a character: the main block, the numeric keypad and the JIS
/// keys. `LayoutMap::keys_by_char` maps a character back to the main block first.
fn key_codes() -> impl Iterator<Item = u16> {
    0..=94
}

/// The eight combinations of Shift, Caps Lock and Option.
fn mod_combinations() -> impl Iterator<Item = Mods> {
    (0..8u8).map(|bits| Mods {
        shift: bits & 1 != 0,
        caps: bits & 2 != 0,
        option: bits & 4 != 0,
    })
}

/// `UCKeyTranslate` modifier state: the Carbon event modifiers shifted right by eight.
fn modifier_state(mods: Mods) -> u32 {
    u32::from(mods.shift) << 1 | u32::from(mods.caps) << 2 | u32::from(mods.option) << 3
}

/// The character of a key, if it types exactly one printable character. Dead keys give
/// an empty output and are therefore left out.
fn single_char(units: &[u16]) -> Option<char> {
    let mut chars = char::decode_utf16(units.iter().copied());
    match (chars.next(), chars.next()) {
        (Some(Ok(c)), None) if !c.is_control() => Some(c),
        _ => None,
    }
}

fn fill_table(map: &mut LayoutMap, mut translate: impl FnMut(u16, u32) -> Option<char>) {
    for mods in mod_combinations() {
        for code in key_codes() {
            if let Some(ch) = translate(code, modifier_state(mods)) {
                map.insert(code, mods, ch);
            }
        }
    }
}

/// `layout` must point to the key layout data of an input source that is still alive.
unsafe fn translate_key(
    layout: *const ffi::UCKeyboardLayout,
    keyboard: u32,
    code: u16,
    state: u32,
) -> Option<char> {
    let mut dead_keys = 0;
    let mut length = 0;
    let mut units = [0u16; 8];
    // SAFETY: the caller guarantees `layout`; the out pointers are valid for the call and
    // `units.len()` is the size of the buffer.
    let status = unsafe {
        ffi::UCKeyTranslate(
            layout,
            code,
            ffi::KEY_ACTION_DOWN,
            state,
            keyboard,
            0,
            &raw mut dead_keys,
            units.len(),
            &raw mut length,
            units.as_mut_ptr(),
        )
    };
    if status != 0 {
        return None;
    }
    single_char(units.get(..length)?)
}

/// Value of a property of an input source.
///
/// # Safety
/// `T` must be the type the system documents for `key`, and the call must be on the main
/// thread. The result lives as long as `source`.
unsafe fn property<'a, T>(source: &'a CFType, key: &CFString) -> Option<&'a T> {
    // SAFETY: guaranteed by the caller; the pointer is null or a `T` owned by `source`.
    unsafe {
        ffi::TISGetInputSourceProperty(source, key)
            .cast::<T>()
            .as_ref()
    }
}

fn string_property(source: &CFType, key: &CFString) -> Option<String> {
    // SAFETY: only called with keys whose value is a string, from main thread paths.
    unsafe { property::<CFString>(source, key) }.map(ToString::to_string)
}

/// Enabled input sources, all of them or those matching `filter`.
fn source_list(filter: Option<&CFDictionary>) -> Vec<CFRetained<CFType>> {
    // SAFETY: the function follows the Create rule.
    let Some(array) = (unsafe { ffi::TISCreateInputSourceList(filter, 0) }) else {
        return Vec::new();
    };
    // SAFETY: a non-null result is an array that we own; its elements are CF objects.
    let array: CFRetained<CFArray<CFType>> = unsafe { CFRetained::from_raw(array.cast()) };
    array.iter().collect()
}

/// Tables of the enabled layouts that have key data; input methods without it are skipped.
fn enabled_layouts(_mtm: MainThreadMarker, cache: &mut Cache) -> Vec<LayoutMap> {
    // SAFETY: no arguments; the constants below are set by the framework at load time.
    let keyboard = u32::from(unsafe { ffi::LMGetKbdType() });
    let mut maps = Vec::new();
    for source in source_list(None) {
        // SAFETY: on the main thread; each key is read as its documented type.
        let (selectable, data, id_key, name_key) = unsafe {
            (
                property::<CFBoolean>(&source, ffi::kTISPropertyInputSourceIsSelectCapable),
                property::<CFData>(&source, ffi::kTISPropertyUnicodeKeyLayoutData),
                ffi::kTISPropertyInputSourceID,
                ffi::kTISPropertyLocalizedName,
            )
        };
        let (Some(true), Some(data)) = (selectable.map(CFBoolean::as_bool), data) else {
            continue;
        };
        let Some(source_id) = string_property(&source, id_key) else {
            continue;
        };
        let name = string_property(&source, name_key).unwrap_or_else(|| source_id.clone());
        let mut map = LayoutMap::new(cache.register(&source_id), source_id, name);
        let layout = data.byte_ptr().cast::<ffi::UCKeyboardLayout>();
        // SAFETY: `layout` is the data of `source`, which lives until the end of the loop body.
        fill_table(&mut map, |code, state| unsafe {
            translate_key(layout, keyboard, code, state)
        });
        maps.push(map);
    }
    maps
}

fn current_source_id() -> Option<String> {
    // SAFETY: the function follows the Create rule; the constant is set at load time.
    unsafe {
        let source = CFRetained::from_raw(ffi::TISCopyCurrentKeyboardInputSource()?);
        string_property(&source, ffi::kTISPropertyInputSourceID)
    }
}

/// `Err` holds the system status, or -1 if the source is no longer enabled.
fn select_source(source_id: &str) -> Result<(), i32> {
    let value = CFString::from_str(source_id);
    // SAFETY: the constant is set by the framework at load time.
    let key = unsafe { ffi::kTISPropertyInputSourceID };
    let filter = CFDictionary::from_slices(&[key], &[&*value]);
    let source = source_list(Some(filter.as_opaque())).into_iter().next();
    let source = source.ok_or(-1)?;
    // SAFETY: a live input source, on the main thread.
    match unsafe { ffi::TISSelectInputSource(&source) } {
        0 => Ok(()),
        status => Err(status),
    }
}

// Only pure logic is tested here: TIS aborts off the main thread, where tests run.
// The live system is checked by `cargo run --example layouts_check`.
#[cfg(test)]
mod tests {
    use super::*;

    fn map(source: &str, letters: &str) -> LayoutMap {
        let mut map = LayoutMap::new(LayoutId(1), source, source);
        for (code, ch) in (0u16..).zip(letters.chars()) {
            map.insert(code, Mods::default(), ch);
        }
        map
    }

    fn installed() -> Vec<LayoutMap> {
        vec![
            map("greek", "αβγ;"),
            map("ru", "фыв."),
            map("en", "asd."),
            map("de", "asdü"),
            map("ru-pc", "фыв,"),
        ]
    }

    fn sources(pair: Option<LayoutPair>) -> Option<(String, String)> {
        pair.map(|p| (p.first.source_id, p.second.source_id))
    }

    fn names(a: &str, b: &str) -> (String, String) {
        (a.to_owned(), b.to_owned())
    }

    #[test]
    fn script_is_that_of_most_letters() {
        let scripts: Vec<Script> = installed().iter().map(script_of).collect();
        assert_eq!(
            scripts,
            [
                Script::Other,
                Script::Cyrillic,
                Script::Latin,
                Script::Latin,
                Script::Cyrillic
            ]
        );
        assert_eq!(script_of(&map("digits", "123")), Script::Other);
    }

    #[test]
    fn default_pair_is_first_latin_and_first_cyrillic() {
        assert_eq!(
            sources(select_pair(installed(), None)),
            Some(names("en", "ru"))
        );
        assert!(select_pair(vec![map("en", "asd")], None).is_none());
        assert!(select_pair(Vec::new(), None).is_none());
    }

    #[test]
    fn the_only_two_layouts_form_a_pair_whatever_their_scripts() {
        let two = vec![map("en", "asd"), map("greek", "αβγ")];
        assert_eq!(sources(select_pair(two, None)), Some(names("en", "greek")));
        let three = vec![map("en", "asd"), map("de", "asdü"), map("greek", "αβγ")];
        assert!(select_pair(three, None).is_none());
    }

    #[test]
    fn preferred_pair_may_be_any_two_layouts() {
        let preferred = names("de", "greek");
        assert_eq!(
            sources(select_pair(installed(), Some(&preferred))),
            Some(preferred)
        );
    }

    #[test]
    fn invalid_preference_falls_back_to_default() {
        for preferred in [names("en", "missing"), names("de", "de")] {
            assert_eq!(
                sources(select_pair(installed(), Some(&preferred))),
                Some(names("en", "ru"))
            );
        }
    }

    #[test]
    fn modifier_state_matches_carbon_bits() {
        let states: Vec<u32> = mod_combinations().map(modifier_state).collect();
        assert_eq!(states, [0, 2, 4, 6, 8, 10, 12, 14]);
    }

    #[test]
    fn only_one_printable_character_is_kept() {
        assert_eq!(single_char(&[0x0444]), Some('ф'));
        assert_eq!(single_char(&[0xd83d, 0xde00]), Some('😀'));
        assert_eq!(single_char(&[]), None);
        assert_eq!(single_char(&[0x000d]), None);
        assert_eq!(single_char(&[0x0061, 0x0062]), None);
        assert_eq!(single_char(&[0xd83d]), None);
    }

    #[test]
    fn table_has_every_key_and_modifier_combination() {
        let mut table = LayoutMap::new(LayoutId(1), "t", "t");
        fill_table(&mut table, |code, state| match (code, state) {
            (0, 0) => Some('a'),
            (0, 2) => Some('A'),
            (83, _) => Some('1'),
            _ => None,
        });
        let shift = Mods {
            shift: true,
            ..Mods::default()
        };
        assert_eq!(table.char_for(0, Mods::default()), Some('a'));
        assert_eq!(table.char_for(0, shift), Some('A'));
        assert_eq!(table.char_for(83, Mods::default()), Some('1'), "keypad");
    }

    #[test]
    fn word_with_keypad_digits_keeps_its_length() {
        // `a` on the main block, then `1` on the main block and on the keypad.
        let layout = |id, letter| {
            let mut table = LayoutMap::new(LayoutId(id), "t", "t");
            fill_table(&mut table, |code, state| match (code, state) {
                (0, 0) => Some(letter),
                (18, 0) | (84, 0) => Some('1'),
                _ => None,
            });
            table
        };
        let pair = LayoutPair {
            first: layout(1, 'a'),
            second: layout(2, 'ф'),
        };
        let typed = [0, 84, 18].map(|code| KeyStroke {
            code,
            mods: Mods::default(),
            layout: LayoutId(1),
        });
        assert_eq!(pair.render(&typed, LayoutId(2)), "ф11");
        assert_eq!(pair.first.keys_by_char()[&'1'].0, 18);
    }

    #[test]
    fn handles_are_stable_and_zero_is_unknown() {
        let mut cache = Cache::default();
        let en = cache.register("en");
        let ru = cache.register("ru");
        assert_ne!(en, ru);
        assert_eq!(cache.register("en"), en);
        assert_eq!(cache.source_of(ru), Some("ru"));
        assert_eq!(cache.id_of("missing"), UNKNOWN);
        assert_eq!(cache.source_of(UNKNOWN), None);
    }

    #[test]
    fn unloaded_provider_is_empty() {
        let layouts = MacLayouts::default();
        assert!(layouts.pair().is_none());
        assert_eq!(layouts.current(), UNKNOWN);
    }
}
