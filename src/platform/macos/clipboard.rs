//! Clipboard save, copy, paste and restore (slice S6).
//!
//! Both operations block for a bounded time and belong on the worker thread. Every item and
//! type of the user's clipboard is saved first; if that is not possible, the clipboard is not
//! used at all.
//!
//! The text is pasted as a promise. When the caller is not the main thread, another process
//! gets it only while the main run loop is running, so the main thread must never wait for
//! a paste.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_app_kit::{
    NSPasteboard, NSPasteboardAccessBehavior, NSPasteboardContentsOptions, NSPasteboardItem,
    NSPasteboardItemDataProvider, NSPasteboardType, NSPasteboardTypeString, NSPasteboardWriting,
};
use objc2_core_foundation::{CFRunLoop, CFRunLoopRunResult, kCFRunLoopDefaultMode};
use objc2_foundation::{NSArray, NSData, NSObject, NSString};

use crate::core::types::{Chord, Copied, Pasted, Probe};
use crate::platform::macos::selection::MAX_SELECTION_UNITS;
use crate::platform::{Clipboard, Injector};

/// Marks content that clipboard managers must not record.
const TRANSIENT_TYPE: &str = "org.nspasteboard.TransientType";

/// Where Chromium keeps the data types of web pages; editors of the VS Code family put their
/// note about the selection there.
const WEB_DATA_TYPE: &str = "org.chromium.web-custom-data";
/// A copied file is not a selected text, although its name comes with it.
const FILE_TYPE: &str = "public.file-url";

/// Pause between two looks at the clipboard.
const STEP: Duration = Duration::from_millis(2);

/// Items of a clipboard, each a list of types with their data.
type Snapshot = Vec<Vec<(Retained<NSString>, Retained<NSData>)>>;

#[derive(Debug)]
pub struct MacClipboard {
    /// `None` is the general clipboard; tests use a private one.
    name: Option<String>,
    /// Longest wait for the application to copy. Real copies took 4-20 ms; the margin is for
    /// long selections and busy applications, because a copy that comes later stays on the
    /// clipboard and its text is not converted.
    copy_wait: Duration,
    /// Longest wait for the application to fetch the pasted text.
    fetch_wait: Duration,
    /// Time left to the application after it has fetched the text.
    settle: Duration,
}

impl Default for MacClipboard {
    fn default() -> Self {
        Self {
            name: None,
            copy_wait: Duration::from_millis(500),
            fetch_wait: Duration::from_secs(1),
            settle: Duration::from_millis(100),
        }
    }
}

impl MacClipboard {
    fn pasteboard(&self) -> Retained<NSPasteboard> {
        match &self.name {
            Some(name) => NSPasteboard::pasteboardWithName(&NSString::from_str(name)),
            None => NSPasteboard::generalPasteboard(),
        }
    }
}

impl Clipboard for MacClipboard {
    fn copy_selection(&self, injector: &dyn Injector) -> Copied {
        let answer = |probe| Copied {
            probe,
            from_empty_selection: None,
        };
        autoreleasepool(|_| {
            let pasteboard = self.pasteboard();
            let Some(saved) = save(&pasteboard) else {
                return answer(Probe::Unavailable);
            };
            let before = pasteboard.changeCount();
            // Puts the clipboard back however this ends.
            let _restore = Restore {
                pasteboard: &pasteboard,
                saved: &saved,
                when: When::ChangedFrom(before),
            };
            injector.chord(Chord::Copy);

            let deadline = Instant::now() + self.copy_wait;
            let mut text = None;
            loop {
                // The count rises before the text is there.
                if pasteboard.changeCount() != before {
                    // SAFETY: an AppKit constant.
                    text = pasteboard.stringForType(unsafe { NSPasteboardTypeString });
                }
                if text.is_some() || Instant::now() >= deadline {
                    break;
                }
                wait(STEP);
            }

            if pasteboard.changeCount() == before {
                return answer(Probe::Empty);
            }
            let is_file = pasteboard
                .types()
                .is_some_and(|types| types.containsObject(&NSString::from_str(FILE_TYPE)));
            if is_file {
                return answer(Probe::Empty);
            }
            let from_empty_selection = pasteboard
                .dataForType(&NSString::from_str(WEB_DATA_TYPE))
                .and_then(|data| empty_selection_note(&data.to_vec()));
            let probe = match text {
                Some(text) if text.length() == 0 => Probe::Empty,
                Some(text) if text.length() <= MAX_SELECTION_UNITS => Probe::Text(text.to_string()),
                _ => Probe::Unavailable,
            };
            Copied {
                probe,
                from_empty_selection,
            }
        })
    }

    /// The previous clipboard is put back unless somebody else has changed it in the meantime.
    fn paste(&self, text: &str, injector: &dyn Injector) -> Pasted {
        autoreleasepool(|_| {
            let pasteboard = self.pasteboard();
            let Some(saved) = save(&pasteboard) else {
                return Pasted::NoClipboard;
            };
            // Kept alive until the clipboard is restored: the text is handed over on demand.
            let provider = Provider::new(text);
            let item = NSPasteboardItem::new();
            // SAFETY: an AppKit constant.
            let types = NSArray::from_slice(&[unsafe { NSPasteboardTypeString }]);
            let promised =
                item.setDataProvider_forTypes(ProtocolObject::from_ref(&*provider), &types);
            item.setData_forType(&NSData::new(), &NSString::from_str(TRANSIENT_TYPE));

            pasteboard
                .prepareForNewContentsWithOptions(NSPasteboardContentsOptions::CurrentHostOnly);
            if !promised || !write(&pasteboard, vec![item]) {
                restore(&pasteboard, &saved);
                return Pasted::NoClipboard;
            }
            let _restore = Restore {
                pasteboard: &pasteboard,
                saved: &saved,
                when: When::StillAt(pasteboard.changeCount()),
            };

            // A fetch before the shortcut is not the application's paste.
            provider.ivars().fetched.store(false, Ordering::SeqCst);
            injector.chord(Chord::Paste);
            let deadline = Instant::now() + self.fetch_wait;
            loop {
                if provider.ivars().fetched.load(Ordering::SeqCst) {
                    wait(self.settle);
                    return Pasted::Done;
                }
                if Instant::now() >= deadline {
                    return Pasted::NotFetched;
                }
                wait(STEP);
            }
        })
    }
}

/// When the saved clipboard is to be put back, by the change count.
enum When {
    ChangedFrom(isize),
    StillAt(isize),
}

struct Restore<'a> {
    pasteboard: &'a NSPasteboard,
    saved: &'a Snapshot,
    when: When,
}

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        let count = self.pasteboard.changeCount();
        let wanted = match self.when {
            When::ChangedFrom(before) => count != before,
            When::StillAt(ours) => count == ours,
        };
        if wanted {
            restore(self.pasteboard, self.saved);
        }
    }
}

/// Reads `isFromEmptySelection` from the note of a VS Code editor, stored as UTF-16.
fn empty_selection_note(data: &[u8]) -> Option<bool> {
    let has = |needle: &str| {
        let needle: Vec<u8> = needle.encode_utf16().flat_map(u16::to_le_bytes).collect();
        data.windows(needle.len()).any(|window| window == needle)
    };
    if has("\"isFromEmptySelection\":false") {
        Some(false)
    } else if has("\"isFromEmptySelection\":true") {
        Some(true)
    } else {
        None
    }
}

/// Waits while serving the run loop of this thread, on which the system may ask for the
/// promised text.
fn wait(time: Duration) {
    let deadline = Instant::now() + time;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        // SAFETY: a CoreFoundation constant.
        let mode = unsafe { kCFRunLoopDefaultMode };
        let result = CFRunLoop::run_in_mode(mode, left.min(STEP).as_secs_f64(), true);
        // A thread without run loop sources returns at once.
        if result == CFRunLoopRunResult::Finished {
            std::thread::sleep(left.min(STEP));
        }
    }
}

/// Everything on the clipboard, or `None` if it cannot be read and so could not be restored.
fn save(pasteboard: &NSPasteboard) -> Option<Snapshot> {
    // The property exists since macOS 15.4.
    if pasteboard.respondsToSelector(sel!(accessBehavior))
        && pasteboard.accessBehavior() == NSPasteboardAccessBehavior::AlwaysDeny
    {
        return None;
    }
    let items = pasteboard.pasteboardItems()?;
    let snapshot: Snapshot = items
        .iter()
        .map(|item| {
            item.types()
                .iter()
                .filter_map(|kind| item.dataForType(&kind).map(|data| (kind, data)))
                .collect()
        })
        .collect();
    // Items without any data: reading was refused.
    if !snapshot.is_empty() && snapshot.iter().all(Vec::is_empty) {
        return None;
    }
    Some(snapshot)
}

fn restore(pasteboard: &NSPasteboard, snapshot: &Snapshot) {
    pasteboard.prepareForNewContentsWithOptions(NSPasteboardContentsOptions::CurrentHostOnly);
    let items: Vec<_> = snapshot
        .iter()
        .filter(|types| !types.is_empty())
        .map(|types| {
            let item = NSPasteboardItem::new();
            for (kind, data) in types {
                let kind: &NSPasteboardType = kind;
                item.setData_forType(data, kind);
            }
            item
        })
        .collect();
    if !items.is_empty() && !write(pasteboard, items) {
        log::error!("the clipboard could not be restored");
    }
}

fn write(pasteboard: &NSPasteboard, items: Vec<Retained<NSPasteboardItem>>) -> bool {
    let items: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = items
        .into_iter()
        .map(ProtocolObject::from_retained)
        .collect();
    pasteboard.writeObjects(&NSArray::from_retained_slice(&items))
}

struct ProviderIvars {
    text: String,
    fetched: AtomicBool,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class does not implement Drop.
    #[unsafe(super(NSObject))]
    #[ivars = ProviderIvars]
    struct Provider;

    unsafe impl NSObjectProtocol for Provider {}

    unsafe impl NSPasteboardItemDataProvider for Provider {
        #[unsafe(method(pasteboard:item:provideDataForType:))]
        fn provide(
            &self,
            _pasteboard: Option<&NSPasteboard>,
            item: &NSPasteboardItem,
            kind: &NSPasteboardType,
        ) {
            item.setString_forType(&NSString::from_str(&self.ivars().text), kind);
            self.ivars().fetched.store(true, Ordering::SeqCst);
        }
    }
);

impl Provider {
    fn new(text: &str) -> Retained<Self> {
        let this = Self::alloc().set_ivars(ProviderIvars {
            text: text.to_owned(),
            fetched: AtomicBool::new(false),
        });
        // SAFETY: the plain initialiser of NSObject.
        unsafe { msg_send![super(this), init] }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use super::*;

    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    /// A private clipboard; the user's clipboard is never touched and no keys are posted.
    struct Fixture {
        clipboard: MacClipboard,
        _lock: MutexGuard<'static, ()>,
    }

    impl Fixture {
        fn new() -> Self {
            let lock = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
            let name = NSPasteboard::pasteboardWithUniqueName().name().to_string();
            Self {
                clipboard: MacClipboard {
                    name: Some(name),
                    copy_wait: Duration::from_millis(50),
                    fetch_wait: Duration::from_millis(100),
                    settle: Duration::from_millis(5),
                },
                _lock: lock,
            }
        }

        fn board(&self) -> Retained<NSPasteboard> {
            self.clipboard.pasteboard()
        }

        /// A text with an image, and a file, as two items.
        fn fill(&self) -> Snapshot {
            let data = |bytes: &[u8]| NSData::with_bytes(bytes);
            let kind = NSString::from_str;
            put(
                &self.board(),
                &vec![
                    vec![
                        (kind("public.utf8-plain-text"), data(b"before")),
                        (kind("public.png"), data(&[0x89, b'P', b'N', b'G', 0, 255])),
                    ],
                    vec![(kind("public.file-url"), data(b"file:///tmp/a.txt"))],
                ],
            );
            save(&self.board()).unwrap()
        }

        fn contents(&self) -> Snapshot {
            save(&self.board()).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // SAFETY: the method has no arguments; the private clipboard is not used afterwards.
            let _: () = unsafe { msg_send![&*self.board(), releaseGlobally] };
        }
    }

    fn put(board: &NSPasteboard, snapshot: &Snapshot) {
        restore(board, snapshot);
    }

    fn put_text(board: &NSPasteboard, text: &str) {
        let kind = NSString::from_str("public.utf8-plain-text");
        put(
            board,
            &vec![vec![(kind, NSData::with_bytes(text.as_bytes()))]],
        );
    }

    /// Plays the application that receives the shortcut.
    struct App<F: Fn(Chord)> {
        on_chord: F,
        seen: RefCell<Vec<Chord>>,
    }

    impl<F: Fn(Chord)> App<F> {
        fn new(on_chord: F) -> Self {
            Self {
                on_chord,
                seen: RefCell::default(),
            }
        }
    }

    impl<F: Fn(Chord)> Injector for App<F> {
        fn type_over(&self, _erase: usize, _out: &[crate::core::types::OutChar]) {
            panic!("the clipboard never types");
        }

        fn chord(&self, chord: Chord) {
            self.seen.borrow_mut().push(chord);
            (self.on_chord)(chord);
        }
    }

    fn text_of(board: &NSPasteboard) -> Option<String> {
        // SAFETY: an AppKit constant.
        let kind = unsafe { NSPasteboardTypeString };
        board.stringForType(kind).map(|text| text.to_string())
    }

    #[test]
    fn copy_returns_the_selection_and_restores_everything() {
        let fixture = Fixture::new();
        let before = fixture.fill();
        let board = fixture.board();
        let app = App::new(|_| put_text(&board, "ghbdtn"));
        let probe = fixture.clipboard.copy_selection(&app).probe;
        assert_eq!(probe, Probe::Text("ghbdtn".into()));
        assert_eq!(*app.seen.borrow(), [Chord::Copy]);
        assert_eq!(fixture.contents(), before);
    }

    #[test]
    fn copy_of_nothing_is_empty_and_leaves_the_clipboard_alone() {
        let fixture = Fixture::new();
        let before = fixture.fill();
        let count = fixture.board().changeCount();
        let probe = fixture.clipboard.copy_selection(&App::new(|_| {})).probe;
        assert_eq!(probe, Probe::Empty);
        assert_eq!(fixture.board().changeCount(), count);
        assert_eq!(fixture.contents(), before);
    }

    #[test]
    fn copy_of_something_that_is_not_text_is_unavailable_and_restored() {
        let fixture = Fixture::new();
        let before = fixture.fill();
        let board = fixture.board();
        let image = vec![vec![(
            NSString::from_str("public.png"),
            NSData::with_bytes(&[1, 2, 3]),
        )]];
        let probe = fixture
            .clipboard
            .copy_selection(&App::new(|_| put(&board, &image)))
            .probe;
        assert_eq!(probe, Probe::Unavailable);
        assert_eq!(fixture.contents(), before);
    }

    #[test]
    fn paste_hands_over_the_text_and_restores_everything() {
        let fixture = Fixture::new();
        let before = fixture.fill();
        let board = fixture.board();
        let got = RefCell::new((None, false));
        let app = App::new(|_| {
            let transient = board
                .types()
                .is_some_and(|types| types.containsObject(&NSString::from_str(TRANSIENT_TYPE)));
            *got.borrow_mut() = (text_of(&board), transient);
        });
        assert_eq!(fixture.clipboard.paste("привет\nмир", &app), Pasted::Done);
        assert_eq!(*got.borrow(), (Some("привет\nмир".to_string()), true));
        assert_eq!(*app.seen.borrow(), [Chord::Paste]);
        assert_eq!(fixture.contents(), before);
    }

    #[test]
    fn paste_that_nobody_fetches_fails_and_restores() {
        let fixture = Fixture::new();
        let before = fixture.fill();
        assert_eq!(
            fixture.clipboard.paste("x", &App::new(|_| {})),
            Pasted::NotFetched
        );
        assert_eq!(fixture.contents(), before);
    }

    #[test]
    fn paste_does_not_overwrite_a_newer_clipboard() {
        let fixture = Fixture::new();
        fixture.fill();
        let board = fixture.board();
        let app = App::new(|_| {
            assert_eq!(text_of(&board).as_deref(), Some("x"));
            put_text(&board, "newer");
        });
        assert_eq!(fixture.clipboard.paste("x", &app), Pasted::Done);
        assert_eq!(text_of(&board).as_deref(), Some("newer"));
    }

    #[test]
    fn an_empty_clipboard_stays_empty() {
        let fixture = Fixture::new();
        let board = fixture.board();
        board.clearContents();
        let app = App::new(|_| put_text(&board, "abc"));
        assert_eq!(
            fixture.clipboard.copy_selection(&app).probe,
            Probe::Text("abc".into())
        );
        assert!(fixture.contents().is_empty());
    }

    #[test]
    fn a_copied_file_is_not_a_selection() {
        let fixture = Fixture::new();
        let before = fixture.fill();
        let board = fixture.board();
        let file = vec![vec![
            (
                NSString::from_str("public.utf8-plain-text"),
                NSData::with_bytes(b"a.txt"),
            ),
            (
                NSString::from_str(FILE_TYPE),
                NSData::with_bytes(b"file:///tmp/a.txt"),
            ),
        ]];
        let app = App::new(|_| put(&board, &file));
        assert_eq!(fixture.clipboard.copy_selection(&app).probe, Probe::Empty);
        assert_eq!(fixture.contents(), before);
    }

    #[test]
    fn the_note_of_a_vs_code_editor_is_read_and_the_clipboard_restored() {
        let fixture = Fixture::new();
        let before = fixture.fill();
        let board = fixture.board();
        for (note, expected) in [("false", Some(false)), ("true", Some(true))] {
            let data: Vec<u8> = format!("{{\"isFromEmptySelection\":{note}}}")
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            let copy = vec![vec![
                (
                    NSString::from_str("public.utf8-plain-text"),
                    NSData::with_bytes(b"abc\n"),
                ),
                (NSString::from_str(WEB_DATA_TYPE), NSData::with_bytes(&data)),
            ]];
            let copied = fixture
                .clipboard
                .copy_selection(&App::new(|_| put(&board, &copy)));
            assert_eq!(copied.from_empty_selection, expected);
            assert_eq!(fixture.contents(), before);
        }
    }

    #[test]
    fn the_clipboard_is_restored_when_the_shortcut_fails() {
        let fixture = Fixture::new();
        let before = fixture.fill();
        let app = App::new(|_| panic!("expected by the test"));
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fixture.clipboard.paste("x", &app)
        }));
        assert!(failed.is_err());
        assert_eq!(fixture.contents(), before);
    }
}
