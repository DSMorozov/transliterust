# Transliterust

A macOS menu bar application for text typed in the wrong keyboard layout. Tap the left Shift key
twice: Transliterust re-types the text in the other layout and switches to that layout.

## What it does

```text
typed with the ABC layout:  ghbdtn
after double left Shift:    привет        (the layout is now Russian)
after double left Shift:    ghbdtn        (turned back)
```

- **Trigger:** two quick taps of the left Shift key.
- **What is converted:** the selected text. If nothing is selected, the last word you typed.
- **Turn back:** a second double tap, with nothing typed or clicked in between, restores the
  previous text. Text longer than 2000 characters cannot be turned back.
- **Size limit:** a selection longer than 100,000 characters (counted as UTF-16 units) is not
  converted.
- **Which two layouts:** the first Latin layout and the first Cyrillic layout in the order of the
  system list. If there is no such pair and exactly two layouts are enabled, those two. You can
  also [name the pair yourself](#hidden-settings). With three or more layouts and no such pair,
  nothing is converted and the settings panel says `Layouts: no suitable pair`.

When the application cannot be sure what it would change, it changes nothing. In a few cases it
finds this out only after it has started; they are listed under
[Known limits](#where-it-works-and-known-limits).

## Requirements

- macOS 14 or later.
- Built and tested on Apple silicon. The released application is built for Apple silicon only;
  Intel Macs are not built or tested.
- Two enabled keyboard layouts that form a pair as described above (for example ABC and Russian).

## Install

Install with Terminal (recommended). Downloading with a browser also works, but then macOS blocks
the first start and you have to lift the block yourself.

### With Terminal (recommended)

Paste this line into Terminal:

```sh
curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/DSMorozov/transliterust/main/install.sh | bash
```

It uses only tools that come with macOS, never uses `sudo`, and needs no GitHub account. The script
([install.sh](install.sh)):

- downloads the latest release from this repository and checks it: the SHA-256 checksum, the code
  signature, the application's identifier and that the signature comes from an Apple-issued
  certificate;
- installs into `/Applications`, or into `~/Applications` if your account cannot write to
  `/Applications`. If a copy is already in the other of the two folders, it stops;
- over an installed copy, requires the same signer as that copy's, quits it if it is running and
  replaces it. If a step fails, the installed copy stays;
- quits every other running copy of Transliterust before it starts the new one, names its folder
  and leaves it on disk;
- starts the application and tells you which [permission](#grant-the-permission) to grant.

A file downloaded with `curl` is not marked as downloaded from the internet, so macOS does not show
the block described [below](#with-a-browser). It also means that macOS does not check the
application for you: install only from this repository. The checksum comes from the same release as
the application, so it shows that the download is complete, not who made it. The signature check
shows that the application is signed with an Apple-issued certificate and unchanged since signing,
not who the signer is.

To read the script before you run it, download it, look at it and then run the file:

```sh
cd "$(mktemp -d)"
curl --proto '=https' --tlsv1.2 -fsSLO https://raw.githubusercontent.com/DSMorozov/transliterust/main/install.sh
less install.sh
bash install.sh
```

`bash install.sh 0.1.1` installs that release instead of the latest one. These variables change
what the script does; with the one-line form, put them before `bash`, as in
`curl ... | TRANSLITERUST_NO_LAUNCH=1 bash`.

| Variable | Effect |
| --- | --- |
| `TRANSLITERUST_VERSION` | Release to install, for example `0.1.1`. |
| `TRANSLITERUST_DEST` | Folder to install into or remove from: a full path, not `/`. |
| `TRANSLITERUST_FORCE=1` | Replace an installed copy that has a different signer, or one that cannot be verified. No effect on `--uninstall`. |
| `TRANSLITERUST_NO_LAUNCH=1` | Do not start the application. Other running copies are then left running. |

### With Terminal, command by command

If you do not want to run a script, run the commands yourself, in one Terminal window. They are for
a first installation; to replace an installed copy, see [Update](#update).

1. Go to an empty temporary folder:

   ```sh
   cd "$(mktemp -d)"
   ```

2. Download the latest release:

   ```sh
   repo=https://github.com/DSMorozov/transliterust
   latest=$(curl --proto '=https' --tlsv1.2 -fsSL -o /dev/null -w '%{url_effective}' "$repo/releases/latest")
   v=${latest##*/v}
   curl --proto '=https' --tlsv1.2 -fsSLO "$repo/releases/download/v$v/Transliterust-$v.zip"
   curl --proto '=https' --tlsv1.2 -fsSLO "$repo/releases/download/v$v/Transliterust-$v.zip.sha256"
   ```

3. Check the download. The command must print `OK`:

   ```sh
   shasum -a 256 -c Transliterust-*.zip.sha256
   ```

4. Unpack in the temporary folder and check the signature. The second command prints nothing when
   the application is signed with an Apple-issued certificate and unchanged since signing (it does
   not show who the signer is):

   ```sh
   ditto -x -k Transliterust-*.zip .
   codesign --verify --deep --strict -R '=anchor apple generic and identifier "local.transliterust"' Transliterust.app
   ```

5. Copy it into Applications and start it. If another copy of Transliterust is running, quit it
   first:

   ```sh
   ditto Transliterust.app /Applications/Transliterust.app
   open /Applications/Transliterust.app
   ```

6. [Grant the permission](#grant-the-permission).

### With a browser

A browser marks what it downloads as coming from the internet (the *quarantine* attribute). macOS
starts a marked application only if Apple has notarized it, that is, checked it in advance. This
build is not notarized, so macOS refuses to open it until you remove the mark or allow the
application.

1. Open the [Releases page](https://github.com/DSMorozov/transliterust/releases) and download
   `Transliterust-<version>.zip` of the latest release.
2. Double-click the zip to unpack it. (Some browsers unpack it on their own.)
3. Drag `Transliterust.app` to the **Applications** folder.
4. Lift the block in one of two ways.
   - In Terminal, remove the mark, then open the application:

     ```sh
     xattr -dr com.apple.quarantine /Applications/Transliterust.app
     open /Applications/Transliterust.app
     ```

   - Or without Terminal: open `Transliterust.app` from Applications. macOS refuses; close the
     message and do not choose **Move to Trash**. Then open **System Settings > Privacy &
     Security**, scroll down to the message about Transliterust and click **Open Anyway**. Confirm
     with your password or Touch ID.
5. The icon appears in the menu bar. The application has no Dock icon and no window of its own.
6. [Grant the permission](#grant-the-permission).

### Update

Run the installation line again:

```sh
curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/DSMorozov/transliterust/main/install.sh | bash
```

By hand: download, unpack and check the new release (steps 1 to 4 of
[command by command](#with-terminal-command-by-command)). Then quit the application with **Quit**
in its settings panel, and in the same Terminal window replace it:

```sh
rm -rf /Applications/Transliterust.app
ditto Transliterust.app /Applications/Transliterust.app
open /Applications/Transliterust.app
```

If your copy is in `~/Applications`, use that folder in these commands.

The permission is tied to the application's identifier and signature, so after an update it
normally stays. If a release is signed with a different certificate, the script stops and says so;
after you replace the application all the same, macOS asks for the permission again.

The script quits the application without its own **Quit**. If it was still waiting to put your
clipboard back (a few seconds, after a copy or paste that was late), that is not done.

### Uninstall

1. If you turned on **Launch at login**, turn it off in the settings panel.
2. Quit and remove the application:

   ```sh
   curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/DSMorozov/transliterust/main/install.sh | bash -s -- --uninstall
   ```

   By hand instead: click **Quit** in the settings panel, then run
   `rm -rf /Applications/Transliterust.app` (or remove the copy in `~/Applications`).

3. To delete the settings as well:

   ```sh
   defaults delete local.transliterust
   ```

   If no setting was ever stored, this only prints an error; that is harmless.

4. In **System Settings > Privacy & Security**, open the section named in the table below, select
   Transliterust and remove it with the **-** button.
5. In **System Settings > General > Login Items**, remove Transliterust if it is still listed.

### Grant the permission

Transliterust needs one permission. The section of **System Settings > Privacy & Security** that
holds it depends on the macOS version:

| macOS | Section |
| --- | --- |
| 14 to 26 | **Accessibility** |
| 27.0 to 27.2 | **Device Control and Data Access** |
| 27.3 and later | **System & App Protection Override** |

1. Click the menu bar icon to open the settings panel. While the permission is missing, the icon is
   a warning triangle, the panel says for example `Accessibility: not granted. Add transliterust
   and allow full access.` and shows a button that opens the section.
2. In that section, add Transliterust (the **+** button, if it is not listed) and turn it on.
3. On macOS 27.3 and later, turn on **Control Your Entire Mac and All Apps** for it. With less
   than that the panel says `limited access` and nothing is converted.
4. If the panel says that the keyboard cannot be watched, quit Transliterust and open it again.

### Launch at login

Turn on **Launch at login** in the settings panel. If macOS asks for approval, allow Transliterust
in **System Settings > General > Login Items**.

## Use

### The double tap

- Each tap is short (held for at most 250 ms). The pause between the taps is at most 300 ms by
  default.
- Caps Lock may be on. With Command, Control, Option, Fn or the right Shift held, nothing happens.
- Keys you type while a conversion is running are held and sent afterwards: for at most 800 ms
  with the last typed word, for a few seconds at most while a selection is handled.

### Settings panel

Click the menu bar icon.

- **Enabled** - when off, the application stops watching the keyboard and mouse.
- **Double-press pause** - 200 to 500 ms.
- **Launch at login**.
- A status text (permission, secure input, the layout pair), the version and the build.
- A button to the permission's section, shown while the permission is missing.
- **Quit**.

### Menu bar icon

- Two key caps with the letters of the pair; the active layout is in front.
- Dimmed: switched off.
- Warning triangle: the permission is missing or the keyboard cannot be watched.

### Hidden settings

Three settings have no control in the panel. They are read at start, so quit and reopen the
application after a change.

Ignore the double tap in some applications (bundle identifiers):

```sh
defaults write local.transliterust excludedApps -array com.apple.TextEdit com.apple.Notes
```

This only disables the hot key there. The application still sees the keys you type in them.

Name the two layouts yourself:

```sh
defaults write local.transliterust layoutPair -array com.apple.keylayout.ABC com.apple.keylayout.Russian
```

Keep the log line about each double tap on disk, for troubleshooting (see
[The system log](#the-system-log)):

```sh
defaults write local.transliterust persistOutcomeLog -bool true
```

Undo with `defaults delete local.transliterust excludedApps` (or `layoutPair`, or
`persistOutcomeLog`).

### The alert sound

The system alert sound means that the application looked at what you asked for and did not do
it, because it could not do it safely. Usually nothing has been changed; the exceptions are under
[Known limits](#where-it-works-and-known-limits). Some requests are ignored without a sound (for
example while secure input is on, or when nothing was typed). The [log](#troubleshooting) names
the reason.

## Where it works and known limits

- **Ordinary applications and browsers:** the last typed word and selected text. The last word is
  also remembered for a text field you leave and return to (up to 8 fields, 10 minutes).
- **Selected text** is taken from macOS Accessibility. Where that reports nothing, the application
  copies with Command+C, and uses the copy only when something proves it is a selection. In some
  applications this gives only the sound. In VS Code, VS Code Insiders, VSCodium and Cursor it
  always copies with Command+C (see [The clipboard](#the-clipboard)).
- **Terminals** (Terminal, Ghostty, iTerm2, WezTerm, kitty, Alacritty, Warp, Hyper): the last typed
  word. A selection is converted only in Terminal and Ghostty, and only if it is part of the
  command you are typing and occurs there once.
- **Claude Code's prompt:** converting a mouse selection inside the prompt works in Ghostty.
- **VS Code, Cursor, VSCodium:** the last typed word, and a selection in the editor or in another
  text area. Do not expect a selection in the integrated terminal to be converted.

Known limits:

- A selection that spans two rows of Claude Code's prompt is not converted.
- In a terminal, a selection that the running program copies itself must be a single line of at
  least 2 characters.
- Do not click while a conversion is running: the new text can be typed at the place you clicked.
- Claude Code: if the session name is so long that fewer than 10 characters of the frame line stay
  in front of it, or if vim command mode is on, a selection is not replaced.
- If replacing a selection in a terminal program fails its check twice in a row, that method is
  switched off until the application is restarted.
- In password managers, remote desktop and virtual machine applications that are known by name,
  selected text is not converted: it is neither read nor copied. The last typed word still is.
- Copied files and spreadsheet cells are not converted.
- Another tool that reacts to a double press of left Shift will act on the same key press. This
  has not been tested.
- Behaviour in an application not named here has not been verified.

Cases in which you hear the alert sound although something has already been changed:

- **Claude Code's prompt, converting a selection.** One Backspace is sent first, to remove the
  selection, and then the screen is checked.
  - If by then another application, another field or the settings panel has the focus, nothing is
    typed and the text stays erased.
  - If the screen does not look as expected, the removed text is typed again only where the screen
    shows it as gone or cannot be read. Otherwise something can stay erased. Where the screen could
    not be read, the text can end up there twice.
  - If the Backspace seems to have removed nothing, a space is typed, so one space can be added.

  The program copied your selection when you made it, so Command+V puts it back, unless you have
  copied something else since.
- **Claude Code's prompt, turning back.** A `.` is typed first to see where the input ends. It can
  stay there if the focus moves, if you click while the input takes more than one row, or if the
  screen does not show it as expected. Delete it by hand.
- **A paste that the application did not take in time** can still arrive: the converted text stays
  on the clipboard for up to about 10 seconds. When this happens while turning back, the text that
  was to be replaced has already been erased; the application's undo (Command+Z) brings it back.

## Privacy and data

**Transliterust does not collect or send any data: it has no network code and writes no typed,
selected or clipboard text to disk.**

That sentence is about the code of this application. It says nothing about macOS itself (iCloud,
Universal Clipboard, system crash reports) or about other applications on your Mac.

### What it does have access to

- **Every key press, in every application, while it is running and enabled.** It watches the
  keyboard system-wide and can hold back and re-send keys. This includes password fields.
- **Password fields.** Two things protect them.
  - While an application switches macOS secure input on, the keys are not delivered to
    Transliterust, and within about a second it drops the line it remembered.
  - Transliterust also asks Accessibility whether the focused element is a secure text field (a
    password field). While it is, what you type is not kept, nothing is remembered for that field,
    and the double tap converts nothing: nothing is copied, no text is read and nothing is typed
    in its place. It gives the alert sound, except where the double tap is ignored anyway (secure
    input on, an excluded application). Keys you press right after the double tap are held for a
    moment and then sent to the field.

  It asks, also in excluded applications and password managers, after a click, a change of
  application or window and a key that is not ordinary typing (such as Enter, Tab, an arrow or a
  shortcut), at the first key of a word, at the double tap, and about once a second while it is
  enabled and it remembers keys or has found a password field. So some keys can be in memory for a
  moment before they are dropped: normally for as long as one question to Accessibility takes (each
  is limited to 0.1 s), longer while a conversion is running, and up to about a second if the focus
  moves to a password field by itself while you are in the middle of a word. If you click elsewhere
  within that second, what was typed can stay remembered with the field you were in before, for up
  to 10 minutes. Right after you leave a password field, the first word may not be convertible.

  **What is not covered:** a password field that neither switches secure input on nor reports
  itself as a secure text field, for example a password prompt in a terminal without secure input,
  or an application that gives Accessibility no description of its fields. If Accessibility does
  not answer, the keys are treated like any others.
- **Mouse clicks and drags** (which button and where), to know when the typed word may no longer be
  at the cursor. It cannot change them.
- **Text on screen through Accessibility.** The permission allows reading and changing text in all
  applications. Transliterust reads the selected text and the text around the cursor. In Ghostty it
  reads the text of the terminal during a conversion, and also right after a mouse selection that the running program copies, before any double tap. It
  changes text only by sending keys and by pasting.
- **The clipboard** (see below).

### What it keeps in memory

All of this is held only in memory and is gone when the application quits:

- the keys of the line you are typing, at most 256. There is no time limit: they stay until
  something ends the line, for example Enter, a change of application or window, an arrow or a
  shortcut, or a click (in a terminal a click does not drop them);
- the keys you press while a conversion is running, password keys included, until they are sent on:
  at most 0.8 s, or 3 s for long operations;
- the last replacement (the old and the new text), so that it can be turned back;
- for up to 8 text fields, the last word or the last replacement, for 10 minutes after you leave
  the field;
- during a conversion, the selected text, a copy of the whole clipboard and, in a terminal, the
  screen text it read (in Ghostty, the text of Claude Code's prompt can be held until the next
  mouse selection);
- after a conversion, your saved clipboard can be kept a little longer: up to about 2 more seconds
  while a late copy is awaited, and up to about 10 seconds, with the converted text, after a paste
  that was not taken.

Turning **Enabled** off stops the watching and drops the remembered keys.

### The clipboard

- To convert a selection that Accessibility does not report (and it cannot show that there is none),
  the application presses Command+C, reads the copy and puts your previous clipboard back. In VS
  Code, VS Code Insiders, VSCodium and Cursor it presses Command+C for every selection conversion,
  also when Accessibility reports the selection. With nothing selected, these and some other code
  editors (such as Sublime Text, Zed, JetBrains editors and Android Studio) copy the whole current
  line, so text you did not select is briefly on the clipboard. **For that moment the selected text
  is on the clipboard, and a clipboard history tool or Universal Clipboard may record it.** The copy
  is made by the other application, so Transliterust cannot mark it as private.
- A copy that arrives late is not always taken back. If it arrives more than half a second after
  Command+C and you have meanwhile pressed a key, clicked or switched application, or if it
  arrives later than about 2.5 seconds, it stays on the clipboard.
- Long or multi-line results are pasted. Transliterust marks its own text as transient and limits
  it to this Mac, but a tool that ignores the mark can still record it. If the target application
  does not take the paste, the converted text can stay on the clipboard for up to about 10 seconds
  before your previous content is put back.
- Putting your previous clipboard back writes it again, which a history tool may list as a new
  entry.
- In a terminal, after a mouse drag, the application watches whether the clipboard changes. If the
  running program copied the selection itself, it reads that copy when you double tap.
- If a new copy is marked as concealed or transient (password managers do this), its text is not
  read. Your previous clipboard is saved and put back as a whole, whatever it holds.

### The system log

Each double tap that the application sees writes **one line to the macOS system log**, also when
nothing is converted. It contains:

- the bundle identifier of the application in front (so the line shows which application you used,
  and when);
- the kind of application, numbers (length of the selection, number of keys, clicks, matches),
  the names of the rule and path taken, and the time it took.

It never contains typed, selected or clipboard text.

**By default macOS keeps this line in memory only.** It is written at the "info" level, which
according to Apple's documentation is not saved to disk unless logging is configured to do so;
tools that collect logs (`log collect`, a system diagnosis) can still save the lines that are in
memory at that moment. The application also logs its own start, permission changes, layout errors
and failures, without your text and without the application in front; macOS saves those to disk
for a limited time. Failures are logged at the error and fault levels. The documentation installed
with macOS does not say whether recording one also saves the info lines that are in memory, so do
not rely on those lines never reaching the disk.

To watch the lines as they are written:

```sh
/usr/bin/log stream --info --predicate 'subsystem == "local.transliterust"'
```

To see the recent ones (older lines that were only in memory are gone):

```sh
/usr/bin/log show --last 5m --info --predicate 'subsystem == "local.transliterust"'
```

To have macOS save the line about each double tap to disk, for troubleshooting, set the hidden
setting and start the application again:

```sh
defaults write local.transliterust persistOutcomeLog -bool true
```

### Network, storage, distribution

- No network code, no update check, no analytics, no crash reporting.
- Stored settings: whether it is enabled and the double-press pause, in the preferences domain
  `local.transliterust` (plus the three hidden settings, if you write them). It also reads macOS's
  setting for the input source shortcuts. The application's code writes no other files; macOS may
  store values of its own for it, such as the position of the menu bar icon.
- The only permission it asks for is the one [above](#grant-the-permission). Newer versions of
  macOS can also control the reading of the clipboard; if that is denied, the application does not
  copy or paste through it. A login item exists only if you turn on **Launch at login**.
- The application is not sandboxed and not notarized. It is signed with an Apple Development
  certificate. The signature of each build contains the name of that certificate, which for an
  Apple Development certificate includes the developer's Apple ID e-mail address and team
  identifier; anyone who has the application can read them.

## Build from source

Requirements: macOS 14 or later, the Xcode command line tools, Rust through `rustup` (the project
is developed with Rust 1.101.0), and a code signing certificate in the keychain.

```sh
git clone https://github.com/DSMorozov/transliterust
cd transliterust
scripts/check.sh    # format, lints, tests, Info.plist
scripts/bundle.sh   # builds and signs target/bundle/Transliterust.app
```

`bundle.sh` uses the single "Apple Development" certificate of your keychain, or the one named in
`CODESIGN_IDENTITY`. It does not sign ad hoc: the signature must stay the same between builds,
otherwise macOS drops the permission. It installs and starts nothing; to install your build, copy
it with `ditto target/bundle/Transliterust.app /Applications/Transliterust.app`.

A locally built binary contains paths inside the home folder of the build machine (where the
crates were downloaded), and so your account name. Keep that in mind before you give a build to
someone else.

To run the checks before every push, enable the hook once per clone:

```sh
git config core.hooksPath .githooks
```

### Continuous integration and releases

- [`build.yml`](.github/workflows/build.yml) runs on every push to `main`: checks, build, signing,
  signature check, and a zip kept for 14 days as a workflow artifact.
- [`release.yml`](.github/workflows/release.yml) runs when a tag `v<version>` is pushed. It refuses
  a tag that does not match the version in `Cargo.toml` or a commit that is not on `main`, runs the
  same build, and publishes a GitHub release with the zip and its checksum. It does not overwrite
  an existing release.

Before adding collaborators: anyone with write access can push a tag on a commit with a changed
workflow, which then receives the signing secrets. Put the secrets into a protected GitHub
environment and restrict who may create `v*` tags.

To release:

1. Set `version` in `Cargo.toml`, run `scripts/check.sh`, and commit `Cargo.toml` and
   `Cargo.lock`. If crates changed, update `THIRD-PARTY-NOTICES.md` too.
2. Push `main` and wait for the build to pass.
3. Tag that commit and push the tag:

   ```sh
   git tag v0.1.0
   git push origin v0.1.0
   ```

Signing on GitHub needs two repository secrets. Set them once, and again after the certificate is
renewed, from a `.p12` export of the certificate:

```sh
scripts/ci-set-signing-secrets.sh --dry-run <file.p12>
scripts/ci-set-signing-secrets.sh <file.p12>
```

## Troubleshooting

Read the last lines of the log (command [above](#the-system-log)). A line looks like this:

```text
hotkey app=com.apple.TextEdit kind=Ordinary path=last_word ax=not_asked read=not_read outcome=converted rule=- selected=0 typed=6 clicks=0 matches=0 ms=40
```

`outcome` says what happened and `rule` why nothing was converted:

| `rule` | Meaning and what to do |
| --- | --- |
| `panel_open`, `excluded_application` | Close the panel, or check `excludedApps`. |
| `secure_input` | A password prompt, or an application that keeps secure input on. |
| `password_field` | The cursor is in a password field; nothing is converted there. |
| `no_layout_pair`, `layout_outside_pair` | Check which layouts are enabled and active. |
| `nothing_remembered` | No typed word is known; select the text. |
| `no_selection_found`, `selection_cannot_be_used` | The application does not give out the selection. |
| `application_never_copied` | Password manager, remote desktop or virtual machine. |
| `terminal_not_supported` | Selections are converted only in Terminal and Ghostty. |
| `terminal_text_not_in_typed_command`, `terminal_text_found_more_than_once`, `terminal_line_not_typed_from_its_start` | Select text that occurs once in the command you typed, or retype the line. |

No log line at all after a double tap: check the permission, the **Enabled** switch and the menu
bar icon.

## Licence

Licensed under either of

- the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)), or
- the MIT licence ([LICENSE-MIT](LICENSE-MIT)),

at your option.

The licences of the third-party crates built into the application are in
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md). All three files are also inside the application,
in `Contents/Resources`.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
the work by you, as defined in the Apache-2.0 licence, shall be dual licensed as above, without any
additional terms or conditions.
