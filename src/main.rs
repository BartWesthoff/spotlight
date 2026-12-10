//! Spotlight-style launcher for XFCE: search applications, files and folders.
//!
//! Rust rebuild of an earlier Python/Gtk3 launcher.
//! Behaviour is kept identical; the index scan that cost ~100ms per keystroke
//! in Python now runs in native code over the same in-memory item list.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

const WIDTH: i32 = 720;
const MAX_RESULTS: usize = 60;
const VISIBLE_ROWS: i32 = 8;
const ROW_HEIGHT: i32 = 54;
const BASE_HEIGHT: i32 = 104;
const INDEX_REFRESH_SECS: u64 = 300;
static DRAW_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

// Directories that add noise or cost without being useful search targets.
const EXCLUDES: &[&str] = &[
    ".git",
    "node_modules",
    "__pycache__",
    ".cache",
    ".venv",
    "venv",
    ".local/share/Trash",
    ".mozilla",
    ".thunderbird",
    ".npm",
    ".cargo/registry",
    "target",
    "gtkroot",
];

// Generated/binary artifacts: pollute results, rarely opened from a launcher.
const EXCLUDED_GLOBS: &[&str] = &[
    "*.so", "*.so.*", "*.dylib", "*.dll", "*.o", "*.a", "*.obj", "*.lo", "*.ko", "*.cu", "*.cubin",
    "*.fatbin", "*.ptx", "*.pyc", "*.pyo", "*.class",
];

const CSS_TEMPLATE: &str = r#"
.spotlight {
    background-color: #1d1d22;
    border: 1px solid #3a3a43;
    border-radius: {radius}px;
}
#entry {
    background-color: transparent;
    background-image: none;
    border: none;
    box-shadow: none;
    color: #f2f2f7;
    font-size: 18px;
    padding: 4px 0px;
}
#entry selection {
    background-color: #4b4b57;
    color: #ffffff;
}
#list {
    background-color: transparent;
}
#list row {
    background-color: transparent;
    border-radius: 9px;
}
#list row:hover {
    background-color: #292930;
}
#list row:selected {
    background-color: #3a3a45;
}
.title {
    color: #f2f2f7;
    font-size: 14px;
    font-weight: 600;
}
.subtitle {
    color: #90909c;
    font-size: 11px;
}
#hint {
    color: #6f6f7a;
    font-size: 11px;
}
"#;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    App,
    File,
    Folder,
}

#[derive(Clone, Debug, PartialEq)]
struct Item {
    kind: Kind,
    app_index: Option<usize>,
    path: Box<str>,
    // name_l + '\0' + path_l packed in one allocation; sep = index of '\0'.
    lower: Box<str>,
    sep: u32,
}

impl Item {
    fn new(kind: Kind, name: String, path: String, app_index: Option<usize>) -> Self {
        let name_l = name.to_lowercase();
        let sep = name_l.len() as u32;
        let mut lower = String::with_capacity(name_l.len() + 1 + path.len());
        lower.push_str(&name_l);
        lower.push('\0');
        lower.push_str(&path.to_lowercase());
        Item {
            kind,
            app_index,
            path: path.into_boxed_str(),
            lower: lower.into_boxed_str(),
            sep,
        }
    }

    fn name_l(&self) -> &str {
        &self.lower[..self.sep as usize]
    }

    fn path_l(&self) -> &str {
        &self.lower[self.sep as usize + 1..]
    }

    fn display_name(&self) -> &str {
        match self.path.rfind('/') {
            Some(i) if i + 1 < self.path.len() => &self.path[i + 1..],
            _ => &self.path,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Freq {
    count: u32,
    last: u64,
}

type FreqMap = HashMap<String, Freq>;

fn frecency_boost(f: &Freq, now: u64) -> i32 {
    if f.count == 0 {
        return 0;
    }
    let count_boost = ((25.0 * (1.0 + f.count as f64).log2()) as i32).min(250);
    let age = now.saturating_sub(f.last);
    let recency = if age < 3_600 {
        100
    } else if age < 86_400 {
        50
    } else if age < 7 * 86_400 {
        20
    } else {
        0
    };
    count_boost + recency
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn freq_path() -> PathBuf {
    let base = match std::env::var("XDG_DATA_HOME") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from(home_dir()).join(".local/share"),
    };
    base.join("spotlight").join("frecency.tsv")
}

fn parse_freq(text: &str) -> FreqMap {
    let mut map = FreqMap::new();
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(count), Some(last), Some(key)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(count), Ok(last)) = (count.parse::<u32>(), last.parse::<u64>()) {
            if !key.is_empty() {
                map.insert(key.to_string(), Freq { count, last });
            }
        }
    }
    map
}

fn format_freq(map: &FreqMap) -> String {
    let mut entries: Vec<(&String, &Freq)> = map.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut out = String::new();
    for (key, f) in entries {
        out.push_str(&format!("{}\t{}\t{}\n", f.count, f.last, key));
    }
    out
}

fn load_freq() -> FreqMap {
    match std::fs::read_to_string(freq_path()) {
        Ok(text) => parse_freq(&text),
        Err(_) => FreqMap::new(),
    }
}

fn save_freq(map: &FreqMap) {
    let path = freq_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, format_freq(map));
}

fn score_token(token: &str, name_l: &str, path_l: &str) -> Option<i32> {
    if token == name_l {
        return Some(1400);
    }
    if name_l.starts_with(token) {
        return Some(1150 - ((name_l.len() - token.len()).min(100) as i32));
    }
    if let Some(pos) = name_l.find(token) {
        let pos = pos as i32;
        let boundary = pos > 0 && name_l[..pos as usize].ends_with(|c: char| " -_.(".contains(c));
        return Some(if boundary {
            950 - pos.min(80)
        } else {
            800 - pos.min(80)
        });
    }
    if !path_l.is_empty() {
        if let Some(pos) = path_l.find(token) {
            return Some(500 - (pos as i32).min(100));
        }
    }
    // Loose subsequence match on the name: "chr" -> "chrome".
    let mut rest = name_l.chars();
    if token.chars().all(|tc| rest.by_ref().any(|nc| nc == tc)) {
        return Some(300);
    }
    None
}

fn expand_home(query: &str, home: &str) -> String {
    match query.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None => query.to_string(),
    }
}

fn collect_matches<'a>(
    items: &'a [Item],
    offset: usize,
    tokens: &[&str],
    query_l: &str,
    freq: &FreqMap,
    now: u64,
) -> Vec<(i32, usize, &'a Item, usize)> {
    let mut matches = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let mut total: i32 = 0;
        let mut ok = true;
        for token in tokens {
            match score_token(token, item.name_l(), item.path_l()) {
                Some(v) => total += v,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        if item.kind == Kind::App {
            total += 60;
        }
        if let Some(f) = freq.get(&*item.path) {
            total += frecency_boost(f, now);
        }
        if item.name_l().starts_with('.') {
            total -= 120;
        }
        if query_l == item.name_l() {
            total += 300;
        }
        matches.push((total, item.name_l().len(), item, offset + i));
    }
    matches
}

fn search_items(items: &[Item], query: &str, home: &str) -> Vec<Item> {
    search_scored(items, query, home, &FreqMap::new(), 0)
}

fn search_scored(items: &[Item], query: &str, home: &str, freq: &FreqMap, now: u64) -> Vec<Item> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    let query = expand_home(query, home);
    let query_l = query.to_lowercase();
    let tokens: Vec<&str> = query_l.split_whitespace().collect();

    let mut matches: Vec<(i32, usize, &Item, usize)> = if items.len() >= 20_000 {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().min(4))
            .unwrap_or(1);
        if threads > 1 {
            let chunk = items.len().div_ceil(threads);
            thread::scope(|s| {
                let handles: Vec<_> = items
                    .chunks(chunk)
                    .enumerate()
                    .map(|(i, c)| {
                        let tokens = &tokens;
                        let query_l = &query_l;
                        let freq = freq;
                        let now = now;
                        s.spawn(move || collect_matches(c, i * chunk, tokens, &query_l, freq, now))
                    })
                    .collect();
                handles
                    .into_iter()
                    .flat_map(|h| h.join().expect("search thread panicked"))
                    .collect()
            })
        } else {
            collect_matches(items, 0, &tokens, &query_l, freq, now)
        }
    } else {
        collect_matches(items, 0, &tokens, &query_l, freq, now)
    };
    let cmp = |a: &(i32, usize, &Item, usize), b: &(i32, usize, &Item, usize)| {
        b.0.cmp(&a.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.name_l().cmp(b.2.name_l()))
            .then(a.2.path_l().cmp(b.2.path_l()))
            .then(a.3.cmp(&b.3))
    };
    if matches.len() > MAX_RESULTS {
        matches.select_nth_unstable_by(MAX_RESULTS - 1, cmp);
        matches.truncate(MAX_RESULTS);
    }
    matches.sort_by(cmp);
    matches
        .into_iter()
        .map(|(_, _, item, _)| item.clone())
        .collect()
}

fn home_dir() -> String {
    if let Ok(h) = std::env::var("HOME") {
        if !h.is_empty() {
            return h;
        }
    }
    let user = user_name();
    format!("/home/{user}")
}

fn user_name() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| current_uid().to_string())
}

fn current_uid() -> u32 {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(1000)
}

fn socket_path() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(dir).join(format!("spotlight-{}.sock", current_uid()))
}

fn trim_malloc() {
    extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    unsafe {
        malloc_trim(0);
    }
}

fn load_apps() -> (Vec<Item>, Vec<gio::AppInfo>) {
    let mut apps = Vec::new();
    let mut infos = Vec::new();
    for info in gio::AppInfo::all() {
        if !info.should_show() {
            continue;
        }
        let name = info.name().to_string();
        if !name.is_empty() {
            apps.push(Item::new(Kind::App, name.clone(), name, Some(infos.len())));
            infos.push(info);
        }
    }
    (apps, infos)
}

fn which(prog: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(prog);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

// Plain data owned by the index thread; Item holds !Send GObjects (apps).
type FileData = (Kind, String, String);

fn load_files(home: &str, user: &str) -> Vec<FileData> {
    let mut roots = vec![PathBuf::from(home)];
    for extra in [format!("/run/media/{user}"), format!("/media/{user}")] {
        if Path::new(&extra).is_dir() {
            roots.push(PathBuf::from(extra));
        }
    }

    let fd_bin = which("fd")
        .or_else(|| which("fdfind"))
        .unwrap_or_else(|| PathBuf::from(home).join(".pi/agent/bin/fd"));

    let mut command = Command::new(&fd_bin);
    command
        .args([
            "--type",
            "f",
            "--type",
            "d",
            "--absolute-path",
            "--hidden",
            "--threads",
            "4",
        ])
        .args(EXCLUDES.iter().flat_map(|e| ["--exclude", e]))
        .args(EXCLUDED_GLOBS.iter().flat_map(|e| ["--exclude", e]))
        .arg(".")
        .args(&roots)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("spotlight: file index failed: {e}");
            return Vec::new();
        }
    };

    // Drain stdout concurrently: fd output far exceeds the pipe buffer,
    // waiting for exit before reading would deadlock until the timeout.
    let (out_tx, out_rx) = channel::<String>();
    if let Some(mut stdout) = child.stdout.take() {
        thread::spawn(move || {
            let mut s = String::new();
            let _ = stdout.read_to_string(&mut s);
            let _ = out_tx.send(s);
        });
    }
    // Same 30s budget as the Python version.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
    let _ = child.wait();
    let out = out_rx.recv().unwrap_or_default();

    let mut files = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for line in out.lines() {
        let path = line.trim_end_matches('/');
        if path.is_empty() || !seen.insert(path.to_string()) {
            continue;
        }
        let p = Path::new(path);
        let kind = if p.is_dir() { Kind::Folder } else { Kind::File };
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string());
        files.push((kind, name, path.to_string()));
    }
    files
}

fn notify_existing(path: &Path) -> bool {
    match UnixStream::connect(path) {
        Ok(mut s) => {
            let _ = s.write_all(b"toggle");
            true
        }
        Err(_) => false,
    }
}

fn start_server(path: PathBuf) -> Receiver<()> {
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(_) => {
            let _ = std::fs::remove_file(&path);
            UnixListener::bind(&path).expect("spotlight: cannot bind socket")
        }
    };
    let (tx, rx): (Sender<()>, Receiver<()>) = channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(mut s) => {
                    let mut buf = [0u8; 64];
                    let _ = s.read(&mut buf);
                    if tx.send(()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    rx
}

struct Inner {
    index: Vec<Item>,
    results: Vec<Item>,
    cache_query: Option<String>,
    cache_results: Vec<Item>,
    freq: FreqMap,
    selected: usize,
    building: bool,
    built_at: Option<Instant>,
    grabbed: bool,
    index_rx: Option<Receiver<Vec<FileData>>>,
    toggle_rx: Receiver<()>,
}

struct App {
    window: gtk::Window,
    entry: gtk::Entry,
    canvas: gtk::DrawingArea,
    title_font: gtk::pango::FontDescription,
    subtitle_font: gtk::pango::FontDescription,
    scrolled: gtk::ScrolledWindow,
    hint: gtk::Label,
    icon_theme: gtk::IconTheme,
    icon_cache: RefCell<HashMap<String, Option<gtk::gdk_pixbuf::Pixbuf>>>,
    socket_path: PathBuf,
    home: String,
    apps: Vec<Item>,
    app_infos: Vec<gio::AppInfo>,
    inner: RefCell<Inner>,
}

impl App {
    fn new(toggle_rx: Receiver<()>) -> Rc<Self> {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_property("gtk-application-prefer-dark-theme", true);
        }

        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_decorated(false);
        window.set_resizable(false);
        window.set_skip_taskbar_hint(true);
        window.set_skip_pager_hint(true);
        window.set_type_hint(gtk::gdk::WindowTypeHint::Dialog);
        window.set_keep_above(true);
        window.set_accept_focus(true);
        window.set_focus_on_map(true);
        window.set_title("Spotlight");
        window.set_default_size(WIDTH, BASE_HEIGHT);

        let screen = <gtk::Window as WidgetExt>::screen(&window).expect("spotlight: no screen");
        let composited = screen.is_composited();
        if composited {
            if let Some(visual) = screen.rgba_visual() {
                window.set_visual(Some(&visual));
            }
            window.set_app_paintable(true);
        }
        let css = CSS_TEMPLATE.replace("{radius}", if composited { "14" } else { "0" });
        let provider = gtk::CssProvider::new();
        let _ = provider.load_from_data(css.as_bytes());
        gtk::StyleContext::add_provider_for_screen(
            &screen,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        window.style_context().add_class("spotlight");

        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        window.add(&outer);

        let icon_theme = gtk::IconTheme::default().expect("spotlight: no icon theme");

        let entry = gtk::Entry::new();
        entry.set_widget_name("entry");
        entry.set_placeholder_text(Some("Spotlight Search"));
        entry.set_has_frame(false);
        entry.set_margin_start(16);
        entry.set_margin_end(16);
        entry.set_margin_top(12);
        entry.set_margin_bottom(6);
        let entry_icon = if icon_theme.has_icon("system-search-symbolic") {
            "system-search-symbolic"
        } else {
            "edit-find-symbolic"
        };
        entry.set_icon_from_icon_name(gtk::EntryIconPosition::Primary, Some(entry_icon));
        entry.set_icon_sensitive(gtk::EntryIconPosition::Primary, false);
        outer.pack_start(&entry, false, false, 0);

        let scrolled = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scrolled.set_margin_start(8);
        scrolled.set_margin_end(8);
        scrolled.set_max_content_height(VISIBLE_ROWS * ROW_HEIGHT);
        scrolled.set_propagate_natural_height(true);
        scrolled.set_visible(false);
        outer.pack_start(&scrolled, true, true, 0);

        let canvas = gtk::DrawingArea::new();
        canvas.set_size_request(-1, 0);
        scrolled.add(&canvas);
        canvas.set_visible(true);

        let hint = gtk::Label::new(Some("Type to search apps, files and folders"));
        hint.set_widget_name("hint");
        hint.set_margin_top(4);
        hint.set_margin_bottom(9);
        outer.pack_start(&hint, false, false, 0);

        let (apps, app_infos) = load_apps();
        let app = Rc::new(App {
            apps: apps.clone(),
            app_infos,
            window,
            entry,
            canvas,
            title_font: {
                let mut f = gtk::pango::FontDescription::from_string("Sans 14");
                f.set_size(14 * gtk::pango::SCALE * 3 / 4);
                f.set_weight(gtk::pango::Weight::Semibold);
                f
            },
            subtitle_font: {
                let mut f = gtk::pango::FontDescription::from_string("Sans 11");
                f.set_size(11 * gtk::pango::SCALE * 3 / 4);
                f
            },
            scrolled,
            hint,
            icon_theme,
            icon_cache: RefCell::new(HashMap::new()),
            socket_path: socket_path(),
            home: home_dir(),
            inner: RefCell::new(Inner {
                index: apps,
                results: Vec::new(),
                cache_query: None,
                cache_results: Vec::new(),
                freq: load_freq(),
                selected: 0,
                building: false,
                built_at: None,
                grabbed: false,
                index_rx: None,
                toggle_rx,
            }),
        });
        app
    }

    fn wire(app: &Rc<Self>) {
        {
            let app = Rc::clone(app);
            let entry = app.entry.clone();
            entry.connect_changed(move |entry| {
                let text = entry.text();
                app.render(text.trim());
            });
        }
        {
            let app = Rc::clone(app);
            let entry = app.entry.clone();
            entry.connect_activate(move |_| {
                if let Some(item) = app.selected_item() {
                    app.launch(&item);
                }
            });
        }
        {
            let app = Rc::clone(app);
            let canvas = app.canvas.clone();
            canvas.connect_draw(move |widget, cr| app.draw_rows(widget, cr));
        }
        {
            let app = Rc::clone(app);
            let canvas = app.canvas.clone();
            canvas.connect_button_press_event(move |_widget, event| {
                if event.button() != 1 {
                    return glib::Propagation::Proceed;
                }
                let (_x, y) = event.position();
                if y < 0.0 {
                    return glib::Propagation::Proceed;
                }
                let row = (y / ROW_HEIGHT as f64).floor() as usize;
                let item = app.inner.borrow().results.get(row).cloned();
                if let Some(item) = item {
                    app.inner.borrow_mut().selected = row;
                    app.launch(&item);
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        {
            let app = Rc::clone(app);
            let win = app.window.clone();
            win.connect_key_press_event(move |_, event| app.on_key(event));
        }
        {
            let app = Rc::clone(app);
            let win = app.window.clone();
            win.connect_map_event(move |_, _| {
                app.place_window();
                app.entry.grab_focus();
                app.grab();
                glib::Propagation::Proceed
            });
        }
        {
            let app = Rc::clone(app);
            let win = app.window.clone();
            win.connect_button_press_event(move |widget, event| {
                if !app.inner.borrow().grabbed {
                    return glib::Propagation::Proceed;
                }
                if let Some(w) = widget.window() {
                    if event.window() != Some(w) {
                        return glib::Propagation::Proceed;
                    }
                }
                let (x, y) = event.position();
                let alloc = widget.allocation();
                if !(0.0 <= x && x < alloc.width() as f64 && 0.0 <= y && y < alloc.height() as f64)
                {
                    app.hide_window();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        app.window.connect_draw(|widget, cr| {
            if !widget.is_app_paintable() {
                return glib::Propagation::Proceed;
            }
            let context = widget.style_context();
            let alloc = widget.allocation();
            gtk::render_background(
                &context,
                cr,
                0.0,
                0.0,
                alloc.width() as f64,
                alloc.height() as f64,
            );
            gtk::render_frame(
                &context,
                cr,
                0.0,
                0.0,
                alloc.width() as f64,
                alloc.height() as f64,
            );
            glib::Propagation::Proceed
        });
        let socket_path = app.socket_path.clone();
        app.window.connect_destroy(move |_| {
            let _ = std::fs::remove_file(&socket_path);
            gtk::main_quit();
        });
    }

    fn place_window(&self) {
        let display = gtk::gdk::Display::default().expect("spotlight: no display");
        let mut monitor = display.primary_monitor();
        if let Some(seat) = display.default_seat() {
            if let Some(pointer) = seat.pointer() {
                let (_screen, x, y) = pointer.position();
                if let Some(m) = display.monitor_at_point(x, y) {
                    monitor = Some(m);
                }
            }
        }
        let monitor = monitor.expect("spotlight: no monitor");
        let geometry = monitor.geometry();
        let (mut width, _) = self.window.size();
        if width <= 1 {
            width = WIDTH;
        }
        let x = geometry.x() + (geometry.width() - width) / 2;
        let y = geometry.y() + (60).max(geometry.height() / 7);
        self.window.move_(x, y);
    }

    fn grab(&self) {
        if self.inner.borrow().grabbed {
            return;
        }
        let display = gtk::gdk::Display::default().expect("spotlight: no display");
        let seat = match display.default_seat() {
            Some(s) => s,
            None => return,
        };
        let win = match self.window.window() {
            Some(w) => w,
            None => return,
        };
        let status = seat.grab(
            &win,
            gtk::gdk::SeatCapabilities::KEYBOARD | gtk::gdk::SeatCapabilities::POINTER,
            false,
            None,
            None,
            None,
        );
        self.inner.borrow_mut().grabbed = status == gtk::gdk::GrabStatus::Success;
    }

    fn ungrab(&self) {
        if !self.inner.borrow().grabbed {
            return;
        }
        self.inner.borrow_mut().grabbed = false;
        if let Some(display) = gtk::gdk::Display::default() {
            if let Some(seat) = display.default_seat() {
                seat.ungrab();
            }
        }
    }

    fn update_size(&self, rows: i32) {
        self.window
            .resize(WIDTH, BASE_HEIGHT + rows.min(VISIBLE_ROWS) * ROW_HEIGHT);
    }

    fn show_window(&self) {
        self.entry.set_text("");
        self.update_size(0);
        self.window.show_all();
        self.scrolled.set_visible(false);
        self.window.present();
        self.entry.grab_focus();
        let stale = match self.inner.borrow().built_at {
            Some(at) => at.elapsed() > Duration::from_secs(INDEX_REFRESH_SECS),
            None => false,
        };
        if stale {
            self.rebuild_index();
        }
    }

    fn hide_window(&self) {
        self.ungrab();
        self.window.hide();
        self.entry.set_text("");
    }

    fn rebuild_index(&self) {
        {
            let mut inner = self.inner.borrow_mut();
            if inner.building {
                return;
            }
            inner.building = true;
        }
        let (tx, rx): (Sender<Vec<FileData>>, Receiver<Vec<FileData>>) = channel();
        self.inner.borrow_mut().index_rx = Some(rx);
        let home = self.home.clone();
        let user = user_name();
        thread::spawn(move || {
            let files = load_files(&home, &user);
            let _ = tx.send(files);
        });
    }

    fn poll(&self) {
        // Index finished?
        let finished = {
            let inner = self.inner.borrow();
            match &inner.index_rx {
                Some(rx) => rx.try_recv().ok(),
                None => None,
            }
        };
        if let Some(file_data) = finished {
            {
                let mut inner = self.inner.borrow_mut();
                let files: Vec<Item> = file_data
                    .into_iter()
                    .map(|(kind, name, path)| Item::new(kind, name, path, None))
                    .collect();
                let mut index = self.apps.clone();
                index.extend(files);
                inner.index = index;
                trim_malloc();
                inner.building = false;
                inner.built_at = Some(Instant::now());
                inner.cache_query = None;
                inner.cache_results = Vec::new();
                inner.index_rx = None;
            }
            if self.window.get_visible() {
                let query = self.entry.text().trim().to_string();
                if !query.is_empty() {
                    self.render(&query);
                }
            }
        }
        // Toggle requests from second invocations?
        let mut toggles = 0;
        {
            let inner = self.inner.borrow();
            while let Ok(()) = inner.toggle_rx.try_recv() {
                toggles += 1;
            }
        }
        for _ in 0..toggles {
            if self.window.get_visible() && self.window.is_active() {
                self.hide_window();
            } else {
                self.show_window();
            }
        }
    }

    fn render(&self, query: &str) {
        let results: Vec<Item> = {
            let inner = self.inner.borrow();
            if query.is_empty() {
                Vec::new()
            } else if inner.cache_query.as_deref() == Some(query) {
                inner.cache_results.clone()
            } else {
                search_scored(&inner.index, query, &self.home, &inner.freq, now_unix())
            }
        };
        {
            let mut inner = self.inner.borrow_mut();
            inner.results = results.clone();
            inner.selected = 0;
            if !query.is_empty() {
                inner.cache_query = Some(query.to_string());
                inner.cache_results = results.clone();
            }
        }
        self.canvas
            .set_size_request(-1, results.len() as i32 * ROW_HEIGHT);
        self.canvas.queue_draw();
        self.scrolled.set_visible(!results.is_empty());
        self.update_size(results.len() as i32);
        if query.is_empty() {
            self.hint.set_text("Type to search apps, files and folders");
        } else if results.is_empty() {
            self.hint.set_text("No matches");
        } else {
            self.hint
                .set_text("Up/Down navigate    Enter open    Esc close");
        }
    }

    fn draw_rows(&self, widget: &gtk::DrawingArea, cr: &gtk::cairo::Context) -> glib::Propagation {
        let alloc = widget.allocation();
        let width = alloc.width() as f64;
        let (_x1, clip_y1, _x2, clip_y2) =
            cr.clip_extents().unwrap_or((0.0, 0.0, f64::MAX, f64::MAX));
        DRAW_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let inner = self.inner.borrow();
        for (i, item) in inner.results.iter().enumerate() {
            let y = i as f64 * ROW_HEIGHT as f64;
            if y + (ROW_HEIGHT as f64) < clip_y1 || y > clip_y2 {
                continue;
            }
            if i == inner.selected {
                cr.set_source_rgba(0.227, 0.227, 0.271, 1.0);
                let r = 9.0;
                let (rx, ry, rw, rh) = (2.0, y + 1.0, width - 4.0, ROW_HEIGHT as f64 - 2.0);
                cr.new_path();
                cr.move_to(rx + r, ry);
                cr.line_to(rx + rw - r, ry);
                cr.arc(rx + rw - r, ry + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
                cr.line_to(rx + rw, ry + rh - r);
                cr.arc(
                    rx + rw - r,
                    ry + rh - r,
                    r,
                    0.0,
                    std::f64::consts::FRAC_PI_2,
                );
                cr.line_to(rx + r, ry + rh);
                cr.arc(
                    rx + r,
                    ry + rh - r,
                    r,
                    std::f64::consts::FRAC_PI_2,
                    std::f64::consts::PI,
                );
                cr.line_to(rx, ry + r);
                cr.arc(
                    rx + r,
                    ry + r,
                    r,
                    std::f64::consts::PI,
                    3.0 * std::f64::consts::FRAC_PI_2,
                );
                cr.close_path();
                let _ = cr.fill();
            }
            if let Some(pixbuf) = self.icon_for(item) {
                cr.set_source_pixbuf(&pixbuf, 10.0, y + 13.0);
                let _ = cr.paint();
            }
            let text_w = width - 60.0;
            self.draw_text(
                widget,
                cr,
                item.display_name(),
                &self.title_font,
                (0.949, 0.949, 0.969),
                50.0,
                y + 9.0,
                text_w,
                gtk::pango::EllipsizeMode::End,
            );
            self.draw_text(
                widget,
                cr,
                &self.subtitle(item),
                &self.subtitle_font,
                (0.565, 0.565, 0.612),
                50.0,
                y + 30.0,
                text_w,
                gtk::pango::EllipsizeMode::Middle,
            );
        }
        glib::Propagation::Proceed
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &self,
        widget: &gtk::DrawingArea,
        cr: &gtk::cairo::Context,
        text: &str,
        font: &gtk::pango::FontDescription,
        color: (f64, f64, f64),
        x: f64,
        y: f64,
        width: f64,
        ellipsize: gtk::pango::EllipsizeMode,
    ) {
        #[link(name = "pangocairo-1.0")]
        extern "C" {
            fn pango_cairo_show_layout(cr: *mut std::ffi::c_void, layout: *mut std::ffi::c_void);
        }
        let layout = widget.create_pango_layout(Some(text));
        layout.set_font_description(Some(font));
        layout.set_width((width * gtk::pango::SCALE as f64) as i32);
        layout.set_ellipsize(ellipsize);
        cr.set_source_rgba(color.0, color.1, color.2, 1.0);
        cr.move_to(x, y);
        unsafe {
            pango_cairo_show_layout(
                cr.to_raw_none() as *mut _,
                <gtk::pango::Layout as gtk::glib::object::ObjectType>::as_ptr(&layout) as *mut _,
            )
        }
    }

    fn subtitle(&self, item: &Item) -> String {
        if item.kind == Kind::App {
            return "Application".to_string();
        }
        let parent = Path::new(&*item.path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let shown = if parent == self.home {
            "~".to_string()
        } else if let Some(rest) = parent.strip_prefix(&format!("{}/", self.home)) {
            format!("~/{rest}")
        } else {
            parent
        };
        let label = if item.kind == Kind::Folder {
            "Folder"
        } else {
            "File"
        };
        format!("{label} · {shown}")
    }

    fn icon_for(&self, item: &Item) -> Option<gtk::gdk_pixbuf::Pixbuf> {
        if item.kind == Kind::App {
            let app = self.app_infos.get(item.app_index?)?;
            let key = format!(
                "app:{}",
                app.id()
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| item.display_name().to_string())
            );
            let icon = app.icon()?;
            return self.lookup_icon(&key, &icon, "application-x-executable");
        }
        if item.kind == Kind::Folder {
            let icon = gio::ThemedIcon::new("folder");
            return self.lookup_icon("folder", &icon, "folder");
        }
        let (mime, _) = gio::content_type_guess(Some(&*item.path), &[]);
        let key = format!("mime:{mime}");
        let icon = gio::content_type_get_icon(&mime);
        self.lookup_icon(&key, &icon, "text-x-generic")
    }

    fn lookup_icon<G: glib::object::IsA<gio::Icon>>(
        &self,
        key: &str,
        gicon: &G,
        fallback: &str,
    ) -> Option<gtk::gdk_pixbuf::Pixbuf> {
        if let Some(cached) = self.icon_cache.borrow().get(key) {
            return cached.clone();
        }
        let mut pixbuf = self
            .icon_theme
            .lookup_by_gicon(gicon, 28, gtk::IconLookupFlags::FORCE_SIZE)
            .and_then(|info| info.load_icon().ok());
        if pixbuf.is_none() {
            pixbuf = self
                .icon_theme
                .lookup_icon(fallback, 28, gtk::IconLookupFlags::FORCE_SIZE)
                .and_then(|info| info.load_icon().ok());
        }
        self.icon_cache
            .borrow_mut()
            .insert(key.to_string(), pixbuf.clone());
        pixbuf
    }

    fn on_key(&self, event: &gtk::gdk::EventKey) -> glib::Propagation {
        let key = event.keyval();
        let stop = glib::Propagation::Stop;
        if key == gtk::gdk::keys::constants::space
            && event.state().contains(gtk::gdk::ModifierType::MOD1_MASK)
        {
            self.hide_window();
            return stop;
        }
        if key == gtk::gdk::keys::constants::Escape {
            self.hide_window();
            return stop;
        }
        if key == gtk::gdk::keys::constants::Down || key == gtk::gdk::keys::constants::KP_Down {
            self.move_selection(1);
            return stop;
        }
        if key == gtk::gdk::keys::constants::Up || key == gtk::gdk::keys::constants::KP_Up {
            self.move_selection(-1);
            return stop;
        }
        glib::Propagation::Proceed
    }

    fn move_selection(&self, delta: i32) {
        let next = {
            let mut inner = self.inner.borrow_mut();
            if inner.results.is_empty() {
                return;
            }
            let cur = inner.selected as i32;
            let next = (cur + delta).clamp(0, inner.results.len() as i32 - 1);
            inner.selected = next as usize;
            next as usize
        };
        let adjustment = self.scrolled.vadjustment();
        let top = adjustment.value();
        let page = adjustment.page_size();
        let y0 = next as f64 * ROW_HEIGHT as f64;
        if y0 < top {
            adjustment.set_value(y0);
        } else if y0 + ROW_HEIGHT as f64 > top + page {
            adjustment.set_value(y0 + ROW_HEIGHT as f64 - page);
        }
        self.canvas.queue_draw();
    }

    fn selected_item(&self) -> Option<Item> {
        let inner = self.inner.borrow();
        inner.results.get(inner.selected).cloned()
    }

    fn record_launch(&self, item: &Item) {
        if item.path.is_empty() {
            return;
        }
        let snapshot = {
            let mut inner = self.inner.borrow_mut();
            let e = inner.freq.entry(item.path.to_string()).or_default();
            e.count += 1;
            e.last = now_unix();
            inner.cache_query = None;
            inner.freq.clone()
        };
        save_freq(&snapshot);
    }

    fn launch(&self, item: &Item) {
        self.record_launch(item);
        self.hide_window();
        if item.kind == Kind::App {
            if let Some(idx) = item.app_index {
                if let Some(app) = self.app_infos.get(idx) {
                    if let Err(e) = app.launch(&[], None::<&gio::AppLaunchContext>) {
                        eprintln!("spotlight: cannot launch {}: {e}", item.display_name());
                    }
                }
            }
            return;
        }
        match glib::filename_to_uri(&*item.path, None) {
            Ok(uri) => {
                if let Err(e) =
                    gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>)
                {
                    eprintln!("spotlight: cannot open {}: {e}", item.path);
                }
            }
            Err(e) => eprintln!("spotlight: cannot open {}: {e}", item.path),
        }
    }
}

fn main() {
    let path = socket_path();
    if notify_existing(&path) {
        return;
    }
    gtk::init().expect("spotlight: failed to init GTK");

    let toggle_rx = start_server(path);
    let app = App::new(toggle_rx);
    App::wire(&app);
    app.rebuild_index();
    app.show_window();

    let app_poll = Rc::clone(&app);
    glib::timeout_add_local(Duration::from_millis(50), move || {
        app_poll.poll();
        true.into()
    });

    gtk::main();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: Kind, name: &str, path: &str) -> Item {
        Item::new(kind, name.to_string(), path.to_string(), None)
    }

    #[test]
    fn score_tiers() {
        assert_eq!(score_token("chrome", "chrome", ""), Some(1400));
        assert_eq!(score_token("chr", "chrome", ""), Some(1150 - 3));
        assert_eq!(score_token("chr", "google-chrome", ""), Some(950 - 7));
        assert_eq!(score_token("chr", "xchrome", ""), Some(800 - 1));
        assert_eq!(
            score_token("chr", "firefox", "/home/u/chrome"),
            Some(500 - 8)
        );
        // subsequence only
        assert_eq!(score_token("ggl", "google", ""), Some(300));
        assert_eq!(score_token("zzz", "google", "/home/u/zzz"), Some(500 - 8));
        assert_eq!(score_token("zzz", "google", ""), None);
    }

    #[test]
    fn search_order_and_filters() {
        let items = vec![
            item(Kind::File, "chrome", "/home/u/chrome"),
            item(Kind::App, "chrome", ""),
            item(Kind::File, ".chrome", "/home/u/.chrome"),
            item(Kind::File, "firefox", "/home/u/firefox"),
        ];
        let out = search_items(&items, "chrome", "/home/u");
        assert_eq!(out.len(), 3);
        // app bonus puts the app first; dotfile penalty puts .chrome last
        assert_eq!(out[0].kind, Kind::App);
        assert_eq!(out[2].display_name(), ".chrome");
    }

    #[test]
    fn multi_token_and_tilde() {
        let items = vec![
            item(Kind::File, "main.rs", "/home/u/code/main.rs"),
            item(Kind::File, "main.py", "/home/u/code/main.py"),
            item(Kind::File, "other.rs", "/home/u/code/other.rs"),
        ];
        let out = search_items(&items, "main rs", "/home/u");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].display_name(), "main.rs");

        let out = search_items(&items, "~/code/main", "/home/u");
        assert!(!out.is_empty());
        assert!(out.iter().all(|i| i.path.contains("/code/")));
    }

    #[test]
    fn perf_search_130k_items() {
        let items: Vec<Item> = (0..130_000)
            .map(|i| {
                item(
                    Kind::File,
                    &format!("file{i}.txt"),
                    &format!("/home/u/dir{}/file{i}.txt", i % 500),
                )
            })
            .collect();
        let start = Instant::now();
        let out = search_items(&items, "file12345", "/home/u");
        let elapsed = start.elapsed();
        eprintln!("search 130k items: {elapsed:?}, hits={}", out.len());
        let start = Instant::now();
        let broad = search_items(&items, "file1", "/home/u");
        let elapsed_broad = start.elapsed();
        eprintln!(
            "broad search 130k items: {elapsed_broad:?}, hits={}",
            broad.len()
        );
        assert_eq!(broad.len(), MAX_RESULTS);
        assert!(
            elapsed_broad < Duration::from_millis(400),
            "broad too slow: {elapsed_broad:?}"
        );
        assert!(!out.is_empty());
        assert!(
            elapsed < Duration::from_millis(400),
            "too slow: {elapsed:?}"
        );
    }
    #[test]
    fn top60_selection_is_sorted() {
        let items: Vec<Item> = (0..5000)
            .map(|i| item(Kind::File, &format!("file{i}"), &format!("/home/u/file{i}")))
            .collect();
        let out = search_items(&items, "file", "/home/u");
        assert_eq!(out.len(), MAX_RESULTS);
        for pair in out.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            assert!(
                a.display_name().len() < b.display_name().len()
                    || (a.display_name().len() == b.display_name().len()
                        && a.display_name() < b.display_name()),
                "out of order: {} before {}",
                a.display_name(),
                b.display_name()
            );
        }
        assert_eq!(out[0].display_name(), "file0");
    }
    #[test]
    fn frecency_boost_shape() {
        let now = 100_000_000;
        assert_eq!(frecency_boost(&Freq::default(), now), 0);
        let once = Freq {
            count: 1,
            last: now,
        };
        let many = Freq {
            count: 100,
            last: now,
        };
        assert!(frecency_boost(&many, now) > frecency_boost(&once, now));
        let old = Freq {
            count: 10,
            last: now - 30 * 86_400,
        };
        let fresh = Freq {
            count: 10,
            last: now,
        };
        assert!(frecency_boost(&fresh, now) > frecency_boost(&old, now));
    }

    #[test]
    fn frequent_wins_short_query_exact_still_wins() {
        let now = 1_700_000_000;
        let items = vec![
            item(Kind::File, "file-manager", "/home/u/file-manager"),
            item(Kind::File, "x-firefox", "/home/u/x-firefox"),
            item(Kind::File, "chrome", "/home/u/chrome"),
            item(Kind::File, "chrome-remote", "/home/u/chrome-remote"),
        ];
        let mut freq = FreqMap::new();
        freq.insert(
            "/home/u/x-firefox".into(),
            Freq {
                count: 20,
                last: now,
            },
        );
        freq.insert(
            "/home/u/chrome-remote".into(),
            Freq {
                count: 1000,
                last: now,
            },
        );
        let out = search_scored(&items, "fi", "/home/u", &freq, now);
        assert_eq!(out[0].display_name(), "x-firefox");
        let out = search_scored(&items, "chrome", "/home/u", &freq, now);
        assert_eq!(out[0].display_name(), "chrome");
    }

    #[test]
    fn freq_persistence_roundtrip() {
        let mut map = FreqMap::new();
        map.insert(
            "/home/u/chrome".into(),
            Freq {
                count: 7,
                last: 123,
            },
        );
        map.insert(
            "Firefox".into(),
            Freq {
                count: 1,
                last: 456,
            },
        );
        assert_eq!(parse_freq(&format_freq(&map)), map);
        assert!(parse_freq("garbage\n1\t2\tok\n").contains_key("ok"));
    }
    #[test]
    #[ignore = "bench needs a display: cargo test -- --ignored"]
    fn bench_render() {
        gtk::init().expect("needs DISPLAY");
        let (_tx, rx) = channel();
        let app = App::new(rx);
        App::wire(&app);
        // smoke assertions (single Gtk init per process: fold GUI checks here)
        app.inner.borrow_mut().index = vec![
            item(Kind::File, "chrome", "/home/u/chrome"),
            item(Kind::Folder, "chromium", "/home/u/chromium"),
            item(Kind::File, "firefox", "/home/u/firefox"),
        ];
        app.entry.set_text("chr");
        let ctx = glib::MainContext::default();
        while ctx.iteration(false) {}
        assert_eq!(app.inner.borrow().results.len(), 2);
        assert_eq!(app.canvas.size_request().1, 2 * ROW_HEIGHT);
        assert_eq!(
            app.hint.text(),
            "Up/Down navigate    Enter open    Esc close"
        );
        assert_eq!(
            app.selected_item().expect("selection").display_name(),
            "chrome"
        );
        app.show_window();
        assert_eq!(app.entry.text(), "");
        app.inner.borrow_mut().index = (0..200)
            .map(|i| {
                item(
                    Kind::File,
                    &format!("file{i}"),
                    &format!("/home/u/file{i}.txt"),
                )
            })
            .collect();
        app.render("file");
        let surface =
            gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, 720, 432).unwrap();
        let cr = gtk::cairo::Context::new(&surface).unwrap();
        let start = Instant::now();
        for i in 0..30 {
            app.render(["file", "file1", "file12"][i % 3]);
            app.draw_rows(&app.canvas, &cr);
        }
        let render_avg = start.elapsed() / 30;
        eprintln!(
            "draws after alternating: {}",
            DRAW_CALLS.load(std::sync::atomic::Ordering::Relaxed)
        );
        eprintln!("render 60 rows avg: {render_avg:?}");
        let typed = [
            "f", "fi", "fil", "file", "file1", "file12", "file123", "file1234",
        ];
        let start = Instant::now();
        for i in 0..32 {
            app.render(typed[i % typed.len()]);
            app.draw_rows(&app.canvas, &cr);
        }
        let typing_avg = start.elapsed() / 32;
        eprintln!(
            "draws after typing: {}",
            DRAW_CALLS.load(std::sync::atomic::Ordering::Relaxed)
        );
        eprintln!("render typing seq avg: {typing_avg:?}");
        app.render("file12");
        {
            let inner = app.inner.borrow();
            assert_eq!(
                app.canvas.size_request().1,
                inner.results.len() as i32 * ROW_HEIGHT
            );
            assert_eq!(app.selected_item(), inner.results.first().cloned());
            assert_eq!(inner.selected, 0);
        }
        app.move_selection(1);
        assert_eq!(app.inner.borrow().selected, 1);
    }
    #[test]
    #[ignore = "bench: cargo test -- --ignored"]
    fn mem_estimate() {
        let files = load_files(&home_dir(), &user_name());
        let items: Vec<Item> = files
            .into_iter()
            .map(|(k, n, p)| Item::new(k, n, p, None))
            .collect();
        let string_bytes: usize = items.iter().map(|i| i.path.len() + i.lower.len()).sum();
        let vec_bytes = items.capacity() * std::mem::size_of::<Item>();
        eprintln!(
            "index items={} item_struct={}B vec~{}KB string_caps~{}KB allocs={} malloc_overhead~{}KB",
            items.len(),
            std::mem::size_of::<Item>(),
            vec_bytes / 1024,
            string_bytes / 1024,
            items.len() * 2,
            items.len() * 2 * 16 / 1024,
        );
    }
}
