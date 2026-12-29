//! Manual check of the system layouts (slice S4): `cargo run --example layouts_check`.
//!
//! Prints the current layout and the tables of the pair. With `--switch` it also selects
//! the other layout of the pair and then restores the previous one.

#[cfg(target_os = "macos")]
#[expect(
    clippy::print_stdout,
    clippy::expect_used,
    reason = "a manual check run from a terminal: it prints its result and may stop"
)]
fn main() {
    use std::time::Instant;

    use objc2::MainThreadMarker;
    use transliterust::core::types::Mods;
    use transliterust::platform::LayoutProvider;
    use transliterust::platform::macos::ffi::secure_input_enabled;
    use transliterust::platform::macos::layouts::MacLayouts;

    let mtm = MainThreadMarker::new().expect("main thread");
    let layouts = MacLayouts::default();
    let started = Instant::now();
    layouts.reload(mtm, None);
    println!("reload: {:?}", started.elapsed());
    println!("secure input: {}", secure_input_enabled());

    let Some(pair) = layouts.pair() else {
        println!("no pair of layouts");
        return;
    };
    let before = layouts.current();
    println!("current handle: {}", before.0);

    for map in [&pair.first, &pair.second] {
        println!("\n{} {} ({})", map.id.0, map.source_id, map.name);
        for (label, shift, caps, option) in [
            ("plain", false, false, false),
            ("shift", true, false, false),
            ("caps", false, true, false),
            ("option", false, false, true),
        ] {
            let mods = Mods {
                shift,
                caps,
                option,
            };
            let row: Vec<String> = (0..128)
                .filter_map(|code| Some(format!("{code}:{}", map.char_for(code, mods)?)))
                .collect();
            println!("{label}: {}", row.join(" "));
        }
    }

    if std::env::args().any(|a| a == "--switch") {
        let target = if before == pair.first.id {
            pair.second.id
        } else {
            pair.first.id
        };
        let started = Instant::now();
        layouts.select(target);
        println!("\nselect {}: {:?}", target.0, started.elapsed());
        println!("current after select: {}", layouts.current().0);
        layouts.select(before);
        println!("restored: {}", layouts.current().0);
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}
