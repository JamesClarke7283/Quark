// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Small helpers: paths as the backend sends them, DOM conveniences, timing.

use std::{cell::Cell, future::Future};

use leptos::{html, prelude::*};
use wasm_bindgen::{JsCast, prelude::Closure};

/// Run a future on the UI thread.
pub fn spawn(future: impl Future<Output = ()> + 'static) {
    leptos::task::spawn_local(future);
}

/// Milliseconds since the page loaded, with sub-millisecond resolution.
pub fn now_ms() -> f64 {
    window()
        .performance()
        .map(|performance| performance.now())
        .unwrap_or(0.0)
}

/// Run `f` after `ms` milliseconds, whatever becomes of the reactive scope
/// that asked.
///
/// Leptos's own `set_timeout` belongs to the scope that calls it and is
/// cancelled with it. That suits a view's timers; it is wrong for anything
/// that has to survive an effect's next run, such as dismissing a toast or
/// finishing something the effect itself set in motion.
pub fn later(ms: u32, f: impl FnOnce() + 'static) {
    let callback = Closure::once_into_js(f);
    let delay = i32::try_from(ms).unwrap_or(i32::MAX);
    _ = window()
        .set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), delay);
}

/// Run `f` before the next repaint, whatever becomes of the reactive scope
/// that asked (see [`later`]).
pub fn next_frame(f: impl FnOnce() + 'static) {
    let callback = Closure::once_into_js(f);
    _ = window().request_animation_frame(callback.unchecked_ref());
}

/// Wait on the UI thread without blocking it.
pub async fn sleep(ms: u32) {
    let (done, wait) = futures::channel::oneshot::channel::<()>();
    later(ms, move || {
        _ = done.send(());
    });
    _ = wait.await;
}

thread_local! {
    static IS_MAC: Cell<bool> = const { Cell::new(false) };
}

/// Record the operating system reported by the backend (`AppInfo::os`).
pub fn set_platform(os: &str) {
    IS_MAC.with(|is_mac| is_mac.set(os == "macos" || os == "ios"));
}

/// Whether the interface runs on an Apple system (changes modifier keys and
/// their names).
pub fn is_mac() -> bool {
    IS_MAC.with(Cell::get)
}

// ---------------------------------------------------------------------------
// Paths. They arrive as absolute, platform-native strings; both separators
// are understood so the same code serves Windows.
// ---------------------------------------------------------------------------

fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

/// The separator a path uses (`\` when it contains one and no `/`).
pub fn separator(path: &str) -> char {
    if path.contains('\\') && !path.contains('/') {
        '\\'
    } else {
        '/'
    }
}

/// The final component of a path.
pub fn file_name(path: &str) -> &str {
    let trimmed = path.trim_end_matches(is_sep);
    match trimmed.rfind(is_sep) {
        Some(index) => &trimmed[index + 1..],
        None => trimmed,
    }
}

/// The directory containing `path`, if it has one.
pub fn parent_dir(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches(is_sep);
    let index = trimmed.rfind(is_sep)?;
    if index == 0 {
        return (trimmed.len() > 1).then_some(&trimmed[..1]);
    }
    Some(&trimmed[..index])
}

/// `dir` and `name` joined with the directory's separator.
pub fn join_path(dir: &str, name: &str) -> String {
    let sep = separator(dir);
    let dir = dir.trim_end_matches(is_sep);
    let name = name.trim_start_matches(is_sep);
    if dir.is_empty() {
        format!("{sep}{name}")
    } else {
        format!("{dir}{sep}{name}")
    }
}

/// `path` relative to `root` when it lies inside it, otherwise unchanged.
pub fn relative_path<'a>(root: &str, path: &'a str) -> &'a str {
    let root = root.trim_end_matches(is_sep);
    match path.strip_prefix(root) {
        Some(rest) if rest.starts_with(is_sep) => rest.trim_start_matches(is_sep),
        Some("") => "",
        _ => path,
    }
}

/// Whether `path` is `dir` or lies below it.
pub fn is_within(dir: &str, path: &str) -> bool {
    let dir = dir.trim_end_matches(is_sep);
    match path.strip_prefix(dir) {
        Some(rest) => rest.is_empty() || rest.starts_with(is_sep),
        None => false,
    }
}

/// The extension of the final component, lowercase, without the dot.
pub fn extension(path: &str) -> Option<String> {
    let name = file_name(path);
    let index = name.rfind('.')?;
    (index > 0 && index + 1 < name.len()).then(|| name[index + 1..].to_ascii_lowercase())
}

/// A path shortened for display: the home directory becomes `~`.
pub fn display_path(path: &str, home: Option<&str>) -> String {
    match home {
        Some(home) if !home.is_empty() && is_within(home, path) => {
            let rest = relative_path(home, path);
            if rest.is_empty() {
                "~".to_owned()
            } else {
                format!("~{}{rest}", separator(path))
            }
        }
        _ => path.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Numbers and text for display.
// ---------------------------------------------------------------------------

/// A byte count for humans: `512 B`, `1.4 kB`, `3.2 MB`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// A duration for humans: `420 ms`, `3.2 s`, `2 min 5 s`.
pub fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        format!("{} min {} s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// How long ago a Unix timestamp in milliseconds was: `just now`, `5 min ago`,
/// `3 h ago`, `2 d ago`, then the date.
pub fn format_ago(then_ms: i64) -> String {
    let now = js_sys::Date::now() as i64;
    let seconds = (now - then_ms).max(0) / 1000;
    match seconds {
        0..=59 => "just now".to_owned(),
        60..=3599 => format!("{} min ago", seconds / 60),
        3600..=86_399 => format!("{} h ago", seconds / 3600),
        86_400..=2_591_999 => format!("{} d ago", seconds / 86_400),
        _ => {
            let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(then_ms as f64));
            format!(
                "{}-{:02}-{:02}",
                date.get_full_year(),
                date.get_month() + 1,
                date.get_date()
            )
        }
    }
}

/// `1 file`, `3 files`.
pub fn plural(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

// ---------------------------------------------------------------------------
// DOM.
// ---------------------------------------------------------------------------

/// The element an event was dispatched to.
pub fn event_element(event: &web_sys::Event) -> Option<web_sys::Element> {
    event.target()?.dyn_into::<web_sys::Element>().ok()
}

/// The nearest ancestor of the event's target (or the target itself) that
/// matches a CSS selector.
pub fn event_closest(event: &web_sys::Event, selector: &str) -> Option<web_sys::Element> {
    let target = event.target()?;
    let element = match target.dyn_into::<web_sys::Element>() {
        Ok(element) => element,
        // Text nodes: start from the parent element.
        Err(target) => target.dyn_into::<web_sys::Node>().ok()?.parent_element()?,
    };
    element.closest(selector).ok().flatten()
}

/// The element that currently has keyboard focus.
pub fn active_element() -> Option<web_sys::Element> {
    document().active_element()
}

/// Whether keyboard focus is in a text input that is not the code editor's
/// (so that plain typing shortcuts must be left alone).
pub fn focus_in_text_input() -> bool {
    active_element().is_some_and(|element| {
        let tag = element.tag_name();
        (tag == "INPUT" || tag == "TEXTAREA" || element.has_attribute("contenteditable"))
            && !element.class_list().contains("ed-input")
    })
}

/// Give keyboard focus to an element.
pub fn focus(element: &web_sys::Element) {
    if let Some(element) = element.dyn_ref::<web_sys::HtmlElement>() {
        _ = element.focus();
    }
}

/// Focus the first element matching `selector` on the next frame (after the
/// DOM has been updated).
pub fn focus_later(selector: &'static str) {
    next_frame(move || {
        if let Ok(Some(element)) = document().query_selector(selector) {
            focus(&element);
        }
    });
}

/// The size of an element's content box in CSS pixels, kept current as the
/// layout changes: `(width, height)`.
pub fn use_element_size(node: NodeRef<html::Div>) -> (ReadSignal<f64>, ReadSignal<f64>) {
    type Observer = (web_sys::ResizeObserver, Closure<dyn FnMut(js_sys::Array)>);
    let (width, set_width) = signal(0.0_f64);
    let (height, set_height) = signal(0.0_f64);
    let observer = StoredValue::new_local(None::<Observer>);
    Effect::new(move |_| {
        let Some(element) = node.get() else { return };
        let measure = {
            let element = element.clone();
            move || {
                let (w, h) = (
                    f64::from(element.client_width()),
                    f64::from(element.client_height()),
                );
                if width.get_untracked() != w {
                    set_width.set(w);
                }
                if height.get_untracked() != h {
                    set_height.set(h);
                }
            }
        };
        measure();
        let callback =
            Closure::<dyn FnMut(js_sys::Array)>::new(move |_entries: js_sys::Array| measure());
        if let Ok(created) = web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            created.observe(&element);
            observer.update_value(|slot| {
                if let Some((old, _)) = slot.replace((created, callback)) {
                    old.disconnect();
                }
            });
        }
    });
    on_cleanup(move || {
        observer.try_update_value(|slot| {
            if let Some((old, _)) = slot.take() {
                old.disconnect();
            }
        });
    });
    (width, height)
}

/// The viewport size in CSS pixels.
pub fn viewport() -> (f64, f64) {
    let window = window();
    let width = window
        .inner_width()
        .ok()
        .and_then(|value| value.as_f64())
        .unwrap_or(1280.0);
    let height = window
        .inner_height()
        .ok()
        .and_then(|value| value.as_f64())
        .unwrap_or(800.0);
    (width, height)
}

/// Read a query-string parameter of the page address.
pub fn query_param(name: &str) -> Option<String> {
    let search = window().location().search().ok()?;
    web_sys::UrlSearchParams::new_with_str(&search)
        .ok()?
        .get(name)
}

/// A callback that belongs to whoever holds it.
///
/// Leptos' own `Callback` lives in the reactive scope that created it and
/// dies with that scope. Menus, dialogs and toasts are described in one
/// scope (often a menu item being clicked) and used after it has ended, so
/// their actions are kept in this type instead.
pub struct Handler<A, R = ()>(std::sync::Arc<dyn Fn(A) -> R + Send + Sync>);

impl<A, R> Handler<A, R> {
    pub fn new(run: impl Fn(A) -> R + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(run))
    }

    pub fn run(&self, argument: A) -> R {
        (self.0)(argument)
    }
}

impl<A, R> Clone for Handler<A, R> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_parts() {
        assert_eq!(file_name("/home/me/project/src/main.rs"), "main.rs");
        assert_eq!(file_name("/home/me/project/"), "project");
        assert_eq!(file_name("C:\\Users\\me\\a.txt"), "a.txt");
        assert_eq!(file_name("plain"), "plain");
        assert_eq!(parent_dir("/home/me/a.rs"), Some("/home/me"));
        assert_eq!(parent_dir("/a.rs"), Some("/"));
        assert_eq!(parent_dir("/"), None);
        assert_eq!(parent_dir("C:\\Users\\me"), Some("C:\\Users"));
        assert_eq!(extension("/x/Main.RS"), Some("rs".to_owned()));
        assert_eq!(extension("/x/.gitignore"), None);
        assert_eq!(extension("/x/Makefile"), None);
        assert_eq!(extension("/x/archive.tar.gz"), Some("gz".to_owned()));
    }

    #[test]
    fn joining_and_relativising() {
        assert_eq!(join_path("/home/me", "a.rs"), "/home/me/a.rs");
        assert_eq!(join_path("/home/me/", "a.rs"), "/home/me/a.rs");
        assert_eq!(join_path("C:\\Users\\me", "a.rs"), "C:\\Users\\me\\a.rs");
        assert_eq!(relative_path("/home/me", "/home/me/src/a.rs"), "src/a.rs");
        assert_eq!(relative_path("/home/me/", "/home/me/src/a.rs"), "src/a.rs");
        assert_eq!(
            relative_path("/home/me", "/home/meow/a.rs"),
            "/home/meow/a.rs"
        );
        assert_eq!(relative_path("/home/me", "/home/me"), "");
        assert!(is_within("/home/me", "/home/me/a"));
        assert!(is_within("/home/me", "/home/me"));
        assert!(!is_within("/home/me", "/home/meow"));
        assert_eq!(
            display_path("/home/me/p/a.rs", Some("/home/me")),
            "~/p/a.rs"
        );
        assert_eq!(display_path("/home/me", Some("/home/me")), "~");
        assert_eq!(display_path("/etc/hosts", Some("/home/me")), "/etc/hosts");
    }

    #[test]
    fn human_numbers() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_400), "1.4 kB");
        assert_eq!(format_bytes(3_200_000), "3.2 MB");
        assert_eq!(format_duration(420), "420 ms");
        assert_eq!(format_duration(3_200), "3.2 s");
        assert_eq!(format_duration(125_000), "2 min 5 s");
        assert_eq!(plural(1, "file", "files"), "1 file");
        assert_eq!(plural(0, "file", "files"), "0 files");
    }
}
