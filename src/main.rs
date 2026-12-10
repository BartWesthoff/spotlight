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

#[derive(Clone, PartialEq)]
struct Item {
    kind: Kind,
    name: String,
    path: String,
    app_index: Option<usize>,
    name_l: String,
    path_l: String,
}

impl Item {
    fn new(kind: Kind, name: String, path: String, app_index: Option<usize>) -> Self {
        Item {
            name_l: name.to_lowercase(),
            path_l: path.to_lowercase(),
            kind,
            name,
            path,
            app_index,
        }
    }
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
) -> Vec<(i32, usize, &'a Item, usize)> {
    let mut matches = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let mut total: i32 = 0;
        let mut ok = true;
        for token in tokens {
            match score_token(token, &item.name_l, &item.path_l) {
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
        if item.name_l.starts_with('.') {
            total -= 120;
        }
        if query_l == item.name_l {
            total += 300;
        }
        matches.push((total, item.name_l.len(), item, offset + i));
    }
    matches
}

fn search_items(items: &[Item], query: &str, home: &str) -> Vec<Item> {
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
                        s.spawn(move || collect_matches(c, i * chunk, tokens, &query_l))
                    })
                    .collect();
                handles
                    .into_iter()
                    .flat_map(|h| h.join().expect("search thread panicked"))
                    .collect()
            })
        } else {
            collect_matches(items, 0, &tokens, &query_l)
        }
    } else {
        collect_matches(items, 0, &tokens, &query_l)
    };
    let cmp = |a: &(i32, usize, &Item, usize), b: &(i32, usize, &Item, usize)| {
        b.0.cmp(&a.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.name_l.cmp(&b.2.name_l))
            .then(a.2.path_l.cmp(&b.2.path_l))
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

fn load_apps() -> (Vec<Item>, Vec<gio::AppInfo>) {
    let mut apps = Vec::new();
    let mut infos = Vec::new();
    for info in gio::AppInfo::all() {
        if !info.should_show() {
            continue;
        }
        let name = info.name().to_string();
        if !name.is_empty() {
            apps.push(Item::new(Kind::App, name, String::new(), Some(infos.len())));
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
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut out);
    }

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

struct RowWidgets {
    row: gtk::ListBoxRow,
    image: gtk::Image,
    title: gtk::Label,
    subtitle: gtk::Label,
}

struct Inner {
    files: Vec<Item>,
    index: Vec<Item>,
    results: Vec<Item>,
    cache_query: Option<String>,
    cache_results: Vec<Item>,
    row_pool: Vec<RowWidgets>,
    live_rows: Vec<RowWidgets>,
    building: bool,
    built_at: Option<Instant>,
    grabbed: bool,
    index_rx: Option<Receiver<Vec<FileData>>>,
    toggle_rx: Receiver<()>,
}

struct App {
    window: gtk::Window,
    entry: gtk::Entry,
    listbox: gtk::ListBox,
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

        let listbox = gtk::ListBox::new();
        listbox.set_widget_name("list");
        listbox.set_selection_mode(gtk::SelectionMode::Single);
        listbox.set_activate_on_single_click(true);
        scrolled.add(&listbox);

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
            listbox,
            scrolled,
            hint,
            icon_theme,
            icon_cache: RefCell::new(HashMap::new()),
            socket_path: socket_path(),
            home: home_dir(),
            inner: RefCell::new(Inner {
                files: Vec::new(),
                index: apps,
                results: Vec::new(),
                cache_query: None,
                cache_results: Vec::new(),
                row_pool: Vec::new(),
                live_rows: Vec::new(),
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
            let listbox = app.listbox.clone();
            listbox.connect_row_activated(move |_, row| {
                let idx = row.index();
                let item = app.inner.borrow().results.get(idx as usize).cloned();
                if let Some(item) = item {
                    app.launch(&item);
                }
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
        self.listbox.unselect_all();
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
                inner.files = file_data
                    .into_iter()
                    .map(|(kind, name, path)| Item::new(kind, name, path, None))
                    .collect();
                let mut index = self.apps.clone();
                index.extend(inner.files.iter().cloned());
                inner.index = index;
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
                search_items(&inner.index, query, &self.home)
            }
        };
        let prev: Vec<Item> = {
            let mut inner = self.inner.borrow_mut();
            let prev = if inner.live_rows.len() == inner.results.len() {
                inner.results.clone()
            } else {
                Vec::new()
            };
            inner.results = results.clone();
            if !query.is_empty() {
                inner.cache_query = Some(query.to_string());
                inner.cache_results = results.clone();
            }
            prev
        };
        // LCS over previous vs new results (both ≤60): rows whose item
        // persists in relative order stay in the listbox untouched;
        // only unmatched rows are removed/inserted.
        let (n, m) = (prev.len(), results.len());
        let mut dp = vec![vec![0u32; m + 1]; n + 1];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i][j] = if prev[i] == results[j] {
                    dp[i + 1][j + 1] + 1
                } else {
                    dp[i + 1][j].max(dp[i][j + 1])
                };
            }
        }
        let mut matched_new_of_old: Vec<Option<usize>> = vec![None; n];
        {
            let (mut i, mut j) = (0, 0);
            while i < n && j < m {
                if prev[i] == results[j] {
                    matched_new_of_old[i] = Some(j);
                    i += 1;
                    j += 1;
                } else if dp[i + 1][j] >= dp[i][j + 1] {
                    i += 1;
                } else {
                    j += 1;
                }
            }
        }
        let (old, spares) = {
            let mut inner = self.inner.borrow_mut();
            (
                std::mem::take(&mut inner.live_rows),
                std::mem::take(&mut inner.row_pool),
            )
        };
        let aligned = old.len() == n;
        let mut slots: Vec<Option<RowWidgets>> = (0..m).map(|_| None).collect();
        let mut pool = spares;
        for (oi, w) in old.into_iter().enumerate() {
            match matched_new_of_old
                .get(oi)
                .copied()
                .flatten()
                .filter(|_| aligned)
            {
                Some(nj) => slots[nj] = Some(w),
                None => {
                    self.listbox.remove(&w.row);
                    pool.push(w);
                }
            }
        }
        for j in 0..m {
            if slots[j].is_none() {
                let w = match pool.pop() {
                    Some(w) => {
                        self.fill_row(&w, &results[j]);
                        w
                    }
                    None => self.make_row_widgets(&results[j]),
                };
                self.listbox.insert(&w.row, j as i32);
                slots[j] = Some(w);
            }
        }
        let live: Vec<RowWidgets> = slots
            .into_iter()
            .map(|s| s.expect("diff slot filled"))
            .collect();
        {
            let mut inner = self.inner.borrow_mut();
            inner.live_rows = live;
            inner.row_pool = pool;
        }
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
        if !results.is_empty() {
            self.listbox.show_all();
            if let Some(row) = self.listbox.row_at_index(0) {
                self.listbox.select_row(Some(&row));
            }
        }
    }

    fn make_row_widgets(&self, item: &Item) -> RowWidgets {
        let row = gtk::ListBoxRow::new();
        row.set_size_request(-1, ROW_HEIGHT);

        let bx = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        bx.set_margin_start(10);
        bx.set_margin_end(10);

        let image = gtk::Image::from_icon_name(Some("text-x-generic"), gtk::IconSize::Dnd);
        image.set_size_request(28, 28);
        bx.pack_start(&image, false, false, 0);

        let labels = gtk::Box::new(gtk::Orientation::Vertical, 1);
        labels.set_valign(gtk::Align::Center);

        let title = gtk::Label::new(None::<&str>);
        title.set_xalign(0.0);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.style_context().add_class("title");

        let subtitle = gtk::Label::new(None::<&str>);
        subtitle.set_xalign(0.0);
        subtitle.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        subtitle.style_context().add_class("subtitle");

        labels.pack_start(&title, false, false, 0);
        labels.pack_start(&subtitle, false, false, 0);
        bx.pack_start(&labels, true, true, 0);

        row.add(&bx);
        row.show_all();
        let w = RowWidgets {
            row,
            image,
            title,
            subtitle,
        };
        self.fill_row(&w, item);
        w
    }

    fn fill_row(&self, w: &RowWidgets, item: &Item) {
        match self.icon_for(item) {
            Some(pixbuf) => w.image.set_from_pixbuf(Some(&pixbuf)),
            None => w
                .image
                .set_from_icon_name(Some("text-x-generic"), gtk::IconSize::Dnd),
        }
        w.title.set_text(&item.name);
        w.subtitle.set_text(&self.subtitle(item));
    }

    fn subtitle(&self, item: &Item) -> String {
        if item.kind == Kind::App {
            return "Application".to_string();
        }
        let parent = Path::new(&item.path)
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
                    .unwrap_or_else(|| item.name.clone())
            );
            let icon = app.icon()?;
            return self.lookup_icon(&key, &icon, "application-x-executable");
        }
        if item.kind == Kind::Folder {
            let icon = gio::ThemedIcon::new("folder");
            return self.lookup_icon("folder", &icon, "folder");
        }
        let (mime, _) = gio::content_type_guess(Some(&item.path), &[]);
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
        let rows = self.listbox.children();
        if rows.is_empty() {
            return;
        }
        let current = match self.listbox.selected_row() {
            Some(row) => row.index(),
            None => 0,
        };
        let index = (current + delta).clamp(0, rows.len() as i32 - 1);
        let row = &rows[index as usize];
        let list_row: &gtk::ListBoxRow = row.downcast_ref().expect("row");
        self.listbox.select_row(Some(list_row));

        let adjustment = self.scrolled.vadjustment();
        let alloc = list_row.allocation();
        let top = adjustment.value();
        let page = adjustment.page_size();
        if (alloc.y() as f64) < top {
            adjustment.set_value(alloc.y() as f64);
        } else if (alloc.y() + alloc.height()) as f64 > top + page {
            adjustment.set_value((alloc.y() + alloc.height()) as f64 - page);
        }
    }

    fn selected_item(&self) -> Option<Item> {
        let row = self.listbox.selected_row()?;
        self.inner
            .borrow()
            .results
            .get(row.index() as usize)
            .cloned()
    }

    fn launch(&self, item: &Item) {
        self.hide_window();
        if item.kind == Kind::App {
            if let Some(idx) = item.app_index {
                if let Some(app) = self.app_infos.get(idx) {
                    if let Err(e) = app.launch(&[], None::<&gio::AppLaunchContext>) {
                        eprintln!("spotlight: cannot launch {}: {e}", item.name);
                    }
                }
            }
            return;
        }
        match glib::filename_to_uri(&item.path, None) {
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
        assert_eq!(out[2].name, ".chrome");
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
        assert_eq!(out[0].name, "main.rs");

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
                a.name.len() < b.name.len() || (a.name.len() == b.name.len() && a.name < b.name),
                "out of order: {} before {}",
                a.name,
                b.name
            );
        }
        assert_eq!(out[0].name, "file0");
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
        assert_eq!(app.listbox.children().len(), 2);
        assert_eq!(
            app.hint.text(),
            "Up/Down navigate    Enter open    Esc close"
        );
        assert_eq!(app.selected_item().expect("selection").name, "chrome");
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
        let start = Instant::now();
        for i in 0..30 {
            app.render(["file", "file1", "file12"][i % 3]);
        }
        let render_avg = start.elapsed() / 30;
        eprintln!("render 60 rows avg: {render_avg:?}");
        let typed = [
            "f", "fi", "fil", "file", "file1", "file12", "file123", "file1234",
        ];
        let start = Instant::now();
        for i in 0..32 {
            app.render(typed[i % typed.len()]);
        }
        let typing_avg = start.elapsed() / 32;
        eprintln!("render typing seq avg: {typing_avg:?}");
        app.render("file12");
        {
            let inner = app.inner.borrow();
            assert_eq!(app.listbox.children().len(), inner.results.len());
            assert_eq!(inner.live_rows.len(), inner.results.len());
            for (i, w) in inner.live_rows.iter().enumerate() {
                assert_eq!(w.title.text(), inner.results[i].name.as_str());
                let gtk_row = app
                    .listbox
                    .row_at_index(i as i32)
                    .expect("gtk row at index");
                assert_eq!(gtk_row.as_ptr(), w.row.as_ptr());
            }
        }
    }
}
