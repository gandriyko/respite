//! Respite GUI: sidebar (the central folder and added files → requests), tabs of open files,
//! a plain-text editor (no run buttons or statuses in its lines), response panel.
//! Each file runs with the environment its first line names (`# @env dev`).

mod attach;
mod doc;
mod fixes;
mod help_page;
mod highlight;
mod history_page;
mod keymap;
mod lang;
mod palette;
mod rename;
mod response;
mod runs;
mod settings_page;
mod sidebar;
mod templates;
mod themes;
mod workspace;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, LazyLock},
};

use doc::{Doc, Status};
use gpui::{prelude::FluentBuilder as _, *};
use gpui_component::{
    ActiveTheme as _, Icon, Root, Theme, ThemeMode, WindowExt as _, h_flex, h_resizable, v_resizable,
    input::{Editor, EditorState, InputEvent, InputState, Position, RopeExt as _},
    IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
    resizable_panel,
};
use http_env::Environments;
use http_exec::{Exchange, Executor, Store};

actions!(
    respite,
    [
        RunRequest, SmartPaste, PasteCurl, CopyAsCurl, SaveFile, CloseTab, ToggleSidebar, NextTab, OpenSettings, AddFiles, Import, Quit,
        NextEnvironment, ToggleHistory, InsertFile, RunAll, RunSelected, RepeatLast, CancelRequests, GoToFile, GoToRequest,
        CommandPalette, PrevRequest, NextRequest, QuickFix, RenameSymbol, GoToWorkspaceRequest, FocusEditor, FocusResponse,
        ExpandTemplate, CopyJsonPath, ToggleResponse, ToggleSplit, ShowHelp, ClearAuthTokens, About, FormatRequest
    ]
);

const SAMPLE: &str = include_str!("../sample.http");

/// A notification that is safe while the window is still being built (no `Root` yet: an
/// immediate one panics), so startup paths use this.
fn notify_later(window: &mut Window, cx: &mut App, msg: impl Into<SharedString>) {
    let msg = msg.into();
    window.defer(cx, move |window, cx| window.push_notification(msg, cx));
}

/// The user's `keymap.json`, next to the global `settings.json`.
fn keymap_path(s: &respite_settings::Loaded) -> Option<PathBuf> {
    Some(s.global_path.as_ref()?.parent()?.join("keymap.json"))
}

/// The env file of environment `name` (`None` = Shared, `respite.json`) in the env folder.
fn env_file(name: Option<&str>) -> PathBuf {
    workspace::env_dir().join(name.map_or_else(|| "respite.json".to_string(), |n| format!("respite-{n}.json")))
}

/// A new env file from the template; an existing one is left as is.
fn create_env_file(path: &Path) -> std::io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    std::fs::write(path, RESPITE_TEMPLATE)
}

/// Variables of environment `name`, every environment's name, all variables together, and `name`.
fn env_view(name: Option<String>) -> doc::EnvView {
    let envs = Environments::load(&[]);
    (envs.variables(name.as_deref()), envs.names(), envs.all_variables(), name)
}

/// The env picker's "no named environment" entry: only `respite.json` (shared values) applies.
const SHARED: &str = "Shared";
const RESPITE_TEMPLATE: &str = "{\n  \"baseUrl\": \"http://localhost:8080\"\n}\n";

/// reqwest needs tokio; GPUI has its own executor. Requests run here, results are awaited from GPUI.
static RT: LazyLock<tokio::runtime::Runtime> =
    LazyLock::new(|| tokio::runtime::Runtime::new().expect("tokio runtime"));

/// Aborts the tokio task when the GPUI task awaiting it is dropped (cancel / re-run).
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Respite {
    /// One per environment (cookies and OAuth tokens are per environment; one history).
    executors: HashMap<Option<String>, Arc<Executor>>,
    /// The latest browser / device sign-in instruction, shown while a request waits for it.
    auth_notice: Option<String>,
    auth_tx: tokio::sync::mpsc::UnboundedSender<String>,
    docs: Vec<Doc>,
    current: Option<usize>,
    /// Folders and request files of the central folder; `None` rescans it.
    central: Option<Vec<PathBuf>>,
    /// Files added from elsewhere (the sidebar's Files section).
    files: Vec<PathBuf>,
    /// Expanded files in the sidebar.
    expanded: HashSet<PathBuf>,
    /// `(request_line, method, label)` of files that are not open, parsed when expanded.
    outlines: HashMap<PathBuf, Vec<(usize, String, String)>>,
    rows: Vec<sidebar::Row>,
    sidebar_filter: Entity<InputState>,
    /// Folders are open by default; this holds the collapsed ones.
    collapsed_dirs: HashSet<PathBuf>,
    sidebar: bool,
    /// A dirty tab whose close was requested once; the next close discards it.
    close_armed: Option<PathBuf>,
    /// What Cmd+Alt+L sends again: the file and its request lines.
    last_run: Option<(PathBuf, Vec<usize>)>,
    /// Files being dragged in from Finder; taken on mouse up (see `file_drop`).
    dragged: Option<Vec<PathBuf>>,
    /// The running "run all / selected" sequence; dropping it stops the rest.
    batch: Option<Task<()>>,
    /// Re-renders the open search dialog (Cmd+P …) as its query changes.
    picker_sub: Option<Subscription>,
    /// Read-only editors (selectable, Cmd+F, folding): body with tree-sitter highlighting,
    /// headers/request with the `.http` highlighter.
    resp_body: Entity<EditorState>,
    resp_meta: Entity<EditorState>,
    tab: usize,
    /// What the response editors hold — body: (exchange pointer, raw, filter); other tabs:
    /// (exchange pointer, tab). Reloaded only on a change: `set_value` resets selection and scroll.
    shown: Option<(usize, bool, String)>,
    shown_meta: Option<(usize, usize)>,
    /// The shown body is JSON (filter field, Copy JSON Path).
    body_json: bool,
    settings: respite_settings::Loaded,
    settings_window: Option<WindowHandle<Root>>,
    show_history: bool,
    /// `history/` and `history/running/` mtimes at the last reload (`poll_history`).
    history_stamp: [Option<std::time::SystemTime>; 2],
    /// History column and whether it is descending.
    history_sort: (history_page::SortBy, bool),
    history_scroll: UniformListScrollHandle,
    /// Holds focus when nothing else does (no tabs), so shortcuts still reach the "Respite" context.
    focus: FocusHandle,
    /// Current project's history, newest first; reloaded when the page opens and after runs.
    history: Vec<http_exec::Entry>,
    /// Indices into `history` that match the filter (the list's rows).
    history_rows: Vec<usize>,
    history_pick: Option<(http_exec::Entry, Arc<Exchange>)>,
    history_filter: Entity<InputState>,
    /// Theme's own monospace font, used when `font_family` is empty.
    default_mono: SharedString,
    /// Env files at the last check; a change reloads the environments.
    env_files_seen: Option<Vec<(PathBuf, Option<std::time::SystemTime>)>>,
    /// Tabs, most recently used first (Ctrl+Tab).
    mru: Vec<PathBuf>,
    /// Ctrl+Tab held down: the MRU order when it started and how far it has gone.
    tab_cycle: Option<(Vec<PathBuf>, usize)>,
    /// A live template's remaining fields (Tab jumps to the next).
    template: Option<templates::Session>,
    /// Cmd+J hides the response panel.
    response_open: bool,
    /// Pinned: the panel keeps showing this instead of following the cursor.
    pinned: Option<Shown>,
    /// An older run of the request under the cursor, picked with ‹ ›; dropped when a new run lands.
    older: Option<Older>,
    /// History of the request the panel shows (newest first), loaded when that request changes.
    runs: Option<(Arc<Exchange>, Vec<http_exec::Entry>)>,
    /// Body tab: as received instead of pretty-printed.
    raw: bool,
    /// JSONPath typed under a JSON body.
    body_filter: Entity<InputState>,
    /// What the Body tab shows other than the text editor (image, binary, too big).
    body_other: Option<BodyOther>,
    _subs: Vec<Subscription>,
}

/// What the response panel shows: title (method, label), its state, and whether it has scripts.
#[derive(Clone)]
struct Shown {
    head: (String, String),
    /// `None`: not run yet.
    status: Option<Status>,
    has_scripts: bool,
}

struct Older {
    /// The run it replaced on screen; a newer run of that request drops it.
    latest: Arc<Exchange>,
    ex: Arc<Exchange>,
}

#[derive(Clone)]
enum BodyOther {
    Image(Arc<gpui::Image>),
    Binary,
    TooBig,
}

impl Respite {
    fn new(open: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let base = Store::default_base();
        let files = workspace::load_files(base.as_deref());
        let central = workspace::scan(&workspace::collections_dir());
        let first = central.iter().chain(&files).find(|f| workspace::is_request_file(f)).cloned();
        let readonly = |http: bool, window: &mut Window, cx: &mut App| {
            cx.new(|cx| {
                // Folding only for bodies (JSON nodes); in headers/request it would fold the whole text.
                let mut s = EditorState::new(window, cx)
                    .line_number(false)
                    .soft_wrap(true)
                    .folding(!http)
                    .searchable(true) // Cmd+F; off by default in gpui-component
                    .replaceable(false);
                if http {
                    s.set_highlighter(SharedString::from("http"), cx);
                    s.set_highlighter_factory(Rc::new(|_: &str| Some(Box::new(highlight::HttpHighlighter::default()) as _)), cx);
                }
                s.set_readonly(true, cx);
                s
            })
        };
        let settings = respite_settings::Loaded::load();
        for e in &settings.errors {
            notify_later(window, cx, format!("Settings: {e}"));
        }
        let history_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter: method, URL, name, file, status"));
        let sidebar_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Search requests"));
        let body_filter = cx.new(|cx| InputState::new(window, cx).placeholder("JSONPath filter, e.g. $.items[*].id"));
        // The close button: with unsaved files, ask (as Quit does) instead of closing.
        let view = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            view.update(cx, |this, cx| {
                let dirty = this.docs.iter().any(|d| d.dirty);
                if dirty {
                    this.confirm_quit(window, cx);
                }
                !dirty
            })
            .unwrap_or(true)
        });
        let _subs = vec![
            cx.subscribe_in(&history_filter, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&sidebar_filter, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&body_filter, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            // Remember the current file and cursor for the next launch of this project.
            cx.on_app_quit(|this, cx| {
                this.remember_position(cx);
                async {}
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                if this.settings.settings.appearance == respite_settings::Appearance::System {
                    Theme::sync_system_appearance(Some(window), cx);
                    // Switching mode reloads the highlight theme; re-apply the option.
                    themes::current_line(this.settings.settings.editor.highlight_current_line, cx);
                    themes::sync_text_color(cx);
                }
            }),
        ];
        let (auth_tx, mut auth_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let mut this = Self {
            settings,
            settings_window: None,
            show_history: false,
            history_stamp: [None; 2],
            history_sort: (history_page::SortBy::Time, true),
            history_scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            history: vec![],
            history_rows: vec![],
            history_pick: None,
            history_filter,
            sidebar_filter,
            default_mono: cx.theme().mono_font_family.clone(),
            env_files_seen: None,
            mru: vec![],
            tab_cycle: None,
            template: None,
            response_open: true,
            pinned: None,
            older: None,
            runs: None,
            raw: false,
            body_filter,
            body_other: None,
            _subs,
            executors: HashMap::new(),
            docs: vec![],
            current: None,
            central: Some(central),
            files,
            expanded: HashSet::new(),
            outlines: HashMap::new(),
            collapsed_dirs: HashSet::new(),
            rows: vec![],
            sidebar: true,
            close_armed: None,
            last_run: None,
            dragged: None,
            batch: None,
            picker_sub: None,
            resp_body: readonly(false, window, cx),
            resp_meta: readonly(true, window, cx),
            tab: 0,
            shown: None,
            shown_meta: None,
            body_json: false,
            auth_notice: None,
            auth_tx,
        };
        // Sign-in instructions from the executors (on the request runtime) reach the UI here.
        cx.spawn(async move |this, cx| {
            while let Some(m) = auth_rx.recv().await {
                if this.update(cx, |this, cx| (this.auth_notice, _) = (Some(m), cx.notify())).is_err() {
                    break;
                }
            }
        })
        .detach();
        // An explicit file wins (and joins the list); else the file (and cursor) last used; else
        // the first one; else a sample in the central folder.
        let last = workspace::last_opened(base.as_deref());
        match (open, last, first) {
            (Some(path), _, _) => {
                this.add_file(path.clone());
                this.open(path, None, window, cx);
            }
            (None, Some((path, line, column)), _) => {
                if let Some(ix) = this.open(path, None, window, cx) {
                    this.docs[ix].editor.update(cx, |s, cx| s.set_cursor_position(Position::new(line, column), window, cx));
                }
            }
            (None, None, Some(path)) => {
                this.open(path, None, window, cx);
            }
            (None, None, None) => {
                this.open(workspace::collections_dir().join("untitled.http"), Some(SAMPLE.into()), window, cx);
            }
        }
        this.apply_settings(window, cx);
        this.watch_settings(window, cx);
        this
    }

    /// Open files changed on disk: an unedited tab takes the new text (as an undoable edit), an
    /// edited one keeps the user's text and says so. A changed env file reloads the environments.
    fn check_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for ix in 0..self.docs.len() {
            let d = &mut self.docs[ix];
            let now = doc::mtime(&d.path);
            if now.is_none() || now == d.mtime {
                continue;
            }
            d.mtime = now;
            if d.dirty {
                window.push_notification(format!("{} changed on disk; your unsaved edits are kept (saving overwrites it)", d.name()), cx);
                continue;
            }
            let Ok(disk) = std::fs::read_to_string(&*d.path) else { continue };
            let editor = d.editor.clone();
            editor.update(cx, |s, cx| {
                let old = s.value().to_string();
                if old == disk {
                    return;
                }
                let (range, text) = rename::changed(&old, &disk);
                let rope = s.text();
                let range = lsp_types::Range::new(rope.offset_to_position(range.start), rope.offset_to_position(range.end));
                s.apply_lsp_edits(&vec![lsp_types::TextEdit { range, new_text: text }], window, cx);
            });
            // The edit marks it dirty; it matches the disk.
            self.docs[ix].dirty = false;
            self.outlines.remove(&*self.docs[ix].path.clone());
        }
        let envs = env_stamp();
        if self.env_files_seen.as_ref().is_some_and(|seen| *seen != envs) {
            self.reload_envs(cx);
        }
        self.env_files_seen = Some(envs);
    }

    /// Re-read the settings files when they change on disk (edited by hand, another window).
    // ponytail: polls mtimes every second (with the open files); `notify` if this ever shows up in a profile.
    fn watch_settings(&self, window: &mut Window, cx: &mut Context<Self>) {
        let stamp = |l: &respite_settings::Loaded| {
            [&l.global_path, &keymap_path(l)].map(|p| p.as_ref().and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok()))
        };
        let mut last = stamp(&self.settings);
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                let alive = this.update_in(cx, |this, window, cx| {
                    let now = stamp(&this.settings);
                    this.check_files(window, cx);
                    this.poll_history(cx);
                    if now == last {
                        return;
                    }
                    last = now;
                    let fresh = respite_settings::Loaded::load_from(this.settings.global_path.clone());
                    // A half-written or broken file keeps the current settings.
                    if !fresh.errors.is_empty() {
                        for e in &fresh.errors {
                            window.push_notification(format!("Settings: {e}"), cx);
                        }
                        return;
                    }
                    this.settings = fresh;
                    this.apply_settings(window, cx);
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// The executor of environment `env`, shared by every file that runs with it.
    fn executor(&mut self, env: Option<&str>) -> Arc<Executor> {
        let (s, tx) = (self.settings.settings.clone(), self.auth_tx.clone());
        self.executors
            .entry(env.map(String::from))
            .or_insert_with(|| {
                // ponytail: history limits apply to executors created after a change.
                let exec = Executor::new(respite_cli::open_store(&s), env, "gui");
                exec.set_options(respite_cli::exec_options(&s));
                exec.set_auth_ui(http_exec::AuthUi {
                    notice: Arc::new(move |m| {
                        let _ = tx.send(m);
                    }),
                    ..Default::default()
                });
                Arc::new(exec)
            })
            .clone()
    }

    /// Write one setting to the global file and apply everything live.
    fn set(&mut self, key: &str, value: serde_json::Value, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = self.settings.set(key, value) {
            window.push_notification(format!("Settings not saved: {e}"), cx);
        }
        self.apply_settings(window, cx);
        cx.notify();
    }

    fn apply_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use respite_settings::Appearance as A;
        let s = self.settings.settings.clone();
        themes::select(&s.theme, cx);
        match s.appearance {
            A::System => Theme::sync_system_appearance(Some(window), cx),
            A::Light => Theme::change(ThemeMode::Light, Some(window), cx),
            A::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
        }
        themes::current_line(s.editor.highlight_current_line, cx);
        themes::sync_text_color(cx);
        let t = Theme::global_mut(cx);
        t.font_size = px(s.ui_font_size);
        t.mono_font_size = px(s.font_size);
        t.mono_font_family = if s.font_family.is_empty() { self.default_mono.clone() } else { s.font_family.clone().into() };
        for d in &self.docs {
            d.editor.update(cx, |e, cx| {
                e.set_line_number(s.editor.line_numbers, window, cx);
                e.set_soft_wrap(s.editor.soft_wrap, window, cx);
            });
        }
        for exec in self.executors.values() {
            exec.set_options(respite_cli::exec_options(&s));
        }
        for view in [&self.resp_body, &self.resp_meta] {
            view.update(cx, |e, cx| {
                let wrap = s.response.soft_wrap && e.text().len() <= response::WRAP_MAX;
                e.set_soft_wrap(wrap, window, cx)
            });
        }
        for e in keymap::apply(s.keymap, keymap_path(&self.settings).as_deref(), cx) {
            notify_later(window, cx, e);
        }
        set_menus(cx); // the menus show the current shortcuts
        cx.refresh_windows();
    }

    /// Switch to `path`'s tab, opening it first if needed (`text` overrides the file content).
    fn open(&mut self, path: PathBuf, text: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Option<usize> {
        let ix = match self.docs.iter().position(|d| *d.path == path) {
            Some(ix) => ix,
            None => {
                let text = match text.map(Ok).unwrap_or_else(|| std::fs::read_to_string(&path)) {
                    Ok(t) => t,
                    Err(e) => {
                        notify_later(window, cx, format!("{}: {e}", path.display()));
                        return None;
                    }
                };
                // Env files are plain JSON (tree-sitter highlighting, no requests).
                let http = !workspace::is_env_file(&path);
                let env_name = if http { http_syntax::parse(&text).env } else { None };
                let env = env_view(env_name);
                let exec = self.executor(env.3.as_deref());
                let st = &self.settings.settings;
                let (line_numbers, soft_wrap) = (st.editor.line_numbers, st.editor.soft_wrap);
                // Folded row → hidden lines, kept current by the doc; read by the fold placeholder.
                let fold_counts = doc::FoldCounts::default();
                let weak = cx.entity().downgrade();
                let editor = cx.new(|cx| {
                    let mut s = EditorState::new(window, cx)
                        .language(if http { "http" } else { "json" })
                        .searchable(true)
                        .line_number(line_numbers)
                        .soft_wrap(soft_wrap)
                        .default_value(text);
                    if http {
                        // Go to definition in another file (an env file): open it there. Same-file
                        // targets return `false`, so the editor selects them itself.
                        let (this, doc_path) = (weak.clone(), path.clone());
                        s.lsp_mut().show_document = Some(Rc::new(move |p, window, cx| {
                            let Some(target) = lang::uri_path(&p.uri).filter(|t| *t != doc_path) else { return false };
                            let line = p.selection.map_or(0, |r| r.start.line as usize) + 1;
                            this.update(cx, |this, cx| this.go_to(target, line, false, window, cx)).is_ok()
                        }));
                        s.set_highlighter_factory(Rc::new(|_: &str| Some(Box::new(highlight::HttpHighlighter::default()) as _)), cx);
                        s.set_gutter_decorations_width(px(3.), cx);
                        // After a folded line (e.g. a long body's preview); clicking it unfolds.
                        // The text colour, for contrast in every theme (`primary` / `muted` are grey in some).
                        // Read at paint time: the first editor is built before the theme is applied.
                        let counts = fold_counts.clone();
                        s.set_fold_placeholder_renderer(
                            Some(Rc::new(move |row| {
                                let accent = themes::text_color();
                                let label = match counts.borrow().get(&row) {
                                    Some(1) => "⋯ 1 more line".to_string(),
                                    Some(n) => format!("⋯ {n} more lines"),
                                    None => "⋯".to_string(),
                                };
                                div()
                                    .ml_2()
                                    .px_2()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(accent.opacity(0.45))
                                    .bg(accent.opacity(0.1))
                                    .hover(move |s| s.bg(accent.opacity(0.22)))
                                    .text_color(accent)
                                    .text_sm()
                                    .cursor_pointer()
                                    .child(label)
                                    .into_any_element()
                            })),
                            cx,
                        );
                    }
                    if help_page::is_help(&path) {
                        s.set_readonly(true, cx);
                    }
                    s
                });
                let subs = vec![
                    cx.subscribe(&editor, |this, editor, ev: &InputEvent, cx| {
                        let Some(ix) = this.docs.iter().position(|d| d.editor == editor) else { return };
                        if let InputEvent::Change = ev {
                            let d = &mut this.docs[ix];
                            d.dirty = true;
                            d.reparse(cx);
                            // The first line's `# @env` changed: run with that environment now.
                            if d.http && d.file.env != d.env_name {
                                this.refresh_env(ix, cx);
                            }
                        }
                    }),
                    // Cursor moves and scrolling only notify; re-render overlays and the active block.
                    cx.observe(&editor, |this, editor, cx| {
                        if let Some(d) = this.docs.iter_mut().find(|d| d.editor == editor) {
                            d.sync_active(cx);
                        }
                        cx.notify();
                    }),
                ];
                self.docs.push(Doc::new(path.clone(), editor, env, exec, subs, fold_counts, cx));
                if let Some(e) = Environments::load(&[]).errors.first() {
                    notify_later(window, cx, format!("Env file skipped: {}: {}", e.0.display(), e.1));
                }
                self.docs.len() - 1
            }
        };
        self.current = Some(ix);
        // Opening a file (sidebar, Cmd+P, F1 …) shows it, so leave the History page.
        self.show_history = false;
        self.touch_mru();
        self.expanded.insert(path);
        // Now, not only on quit: closing the window or killing the process skips the quit hook.
        self.remember_position(cx);
        self.docs[ix].editor.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
        Some(ix)
    }

    fn doc(&self) -> Option<&Doc> {
        self.current.map(|ix| &self.docs[ix])
    }

    /// Any request running in the current tab (or a batch).
    fn running(&self) -> bool {
        self.batch.is_some() || self.doc().is_some_and(|d| !d.running_lines().is_empty())
    }

    /// The current tab goes first in the Ctrl+Tab order (not while Ctrl+Tab is cycling).
    fn touch_mru(&mut self) {
        let Some(path) = self.doc().map(|d| (*d.path).clone()) else { return };
        if self.tab_cycle.is_none() {
            self.mru.retain(|p| *p != path);
            self.mru.insert(0, path);
        }
    }

    /// Ctrl+Tab: the previously used tab; again (Ctrl still held) the one before it, and so on.
    fn next_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open: Vec<PathBuf> = self.mru.iter().filter(|p| self.docs.iter().any(|d| *d.path == **p)).cloned().collect();
        if open.len() < 2 {
            return;
        }
        let (order, at) = self.tab_cycle.get_or_insert((open, 0));
        *at = (*at + 1) % order.len();
        let path = order[*at].clone();
        if let Some(ix) = self.docs.iter().position(|d| *d.path == path) {
            self.select(ix, window, cx);
        }
    }

    fn select(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.docs.len() {
            self.current = Some(ix);
            self.show_history = false;
            self.touch_mru();
            self.remember_position(cx);
            self.docs[ix].editor.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
        }
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.current {
            self.save_doc(ix, window, cx);
        }
    }

    /// Ask before quitting with unsaved files: save them all, discard them, or stay.
    /// Cmd+Q, the Quit menu item and the window's close button all come here.
    fn confirm_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dirty: Vec<String> = self.docs.iter().filter(|d| d.dirty).map(|d| d.name()).collect();
        if dirty.is_empty() {
            cx.quit();
            return;
        }
        let message = match dirty.len() {
            1 => format!("Save changes to {} before quitting?", dirty[0]),
            n => format!("Save changes to {n} files before quitting?"),
        };
        let detail = (dirty.len() > 1).then(|| dirty.join("\n"));
        let answer = window.prompt(PromptLevel::Warning, &message, detail.as_deref(), &["Save All", "Don't Save", "Cancel"], cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(answer) = answer.await else { return };
            this.update_in(cx, |this, window, cx| match answer {
                0 => {
                    let all_saved = (0..this.docs.len()).filter(|&ix| this.docs[ix].dirty).collect::<Vec<_>>().into_iter().all(|ix| this.save_doc(ix, window, cx));
                    // A failed save (shown as a notification) keeps the app open.
                    if all_saved {
                        cx.quit();
                    }
                }
                1 => cx.quit(),
                _ => {}
            })
            .ok();
        })
        .detach();
    }

    /// Write tab `ix` to disk; `false` (with a notification) when that fails.
    fn save_doc(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(d) = self.docs.get_mut(ix) else { return false };
        if help_page::is_help(&d.path) {
            return true; // read-only, in memory only
        }
        let text = d.editor.read(cx).value();
        let saved = std::fs::write(&*d.path, text.as_bytes());
        match saved {
            Ok(()) => {
                d.dirty = false;
                d.mtime = doc::mtime(&d.path);
                let path = (*d.path).clone();
                self.outlines.remove(&path);
                // A new file (e.g. the untitled sample) shows up in the sidebar.
                self.central = None;
                if workspace::is_env_file(&path) {
                    // New variables / environments apply to every open request file right away.
                    self.reload_envs(cx);
                    if let Some((p, e)) = Environments::load(&[]).errors.into_iter().find(|(p, _)| *p == path) {
                        window.push_notification(format!("{} is not valid JSON, so it is skipped: {e}", p.display()), cx);
                    }
                }
                cx.notify();
                true
            }
            Err(e) => {
                window.push_notification(format!("Save failed: {}: {e}", d.path.display()), cx);
                cx.notify();
                false
            }
        }
    }

    /// Current file + cursor (`state.json` → `last_file`); reopened on next launch.
    fn remember_position(&self, cx: &App) {
        // Help has no file to reopen; the file before it stays the one remembered.
        let Some(d) = self.doc().filter(|d| !help_page::is_help(&d.path)) else { return };
        let pos = d.editor.read(cx).cursor_position();
        workspace::save_last_file(Store::default_base().as_deref(), &d.path, pos.line, pos.character);
    }

    /// A dirty tab needs a second close (or a save) — no silent data loss.
    fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.docs.get(ix) else { return };
        if d.dirty && self.close_armed.as_deref() != Some(d.path.as_path()) {
            self.close_armed = Some((*d.path).clone());
            let msg = format!("Unsaved changes in {}. Cmd+S saves, closing again discards them.", d.name());
            window.push_notification(msg, cx);
            return;
        }
        self.close_armed = None;
        let path = (*self.docs.remove(ix).path).clone();
        self.outlines.remove(&path);
        self.current = match self.docs.len() {
            0 => None,
            n => Some(ix.min(n - 1)),
        };
        match self.current {
            Some(ix) => self.select(ix, window, cx),
            // The closed editor may still hold focus; take it, or shortcuts stop working.
            None => window.focus(&self.focus, cx),
        }
        cx.notify();
    }

    fn go_to(&mut self, path: PathBuf, line: usize, run: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.open(path, None, window, cx) else { return };
        self.docs[ix].editor.update(cx, |s, cx| {
            s.set_cursor_position(Position::new(line.saturating_sub(1) as u32, 0), window, cx);
            s.focus(window, cx);
        });
        center_line(self.docs[ix].editor.clone(), line.saturating_sub(1), true, window, cx);
        if run {
            self.send(ix, vec![line], window, cx);
        }
    }

    /// Run one request now (questions were asked by `send`). `overrides`: `@prompt` values and
    /// literal undefined variables; `done` fires when it finishes (dropped if cancelled).
    fn start(
        &mut self,
        ix: usize,
        request_line: usize,
        overrides: HashMap<String, String>,
        done: Option<tokio::sync::oneshot::Sender<()>>,
        cx: &mut Context<Self>,
    ) {
        let d = &mut self.docs[ix];
        let Some(index) = d.file.requests.iter().position(|r| r.request_line == request_line) else { return };
        let (exec, file, path, env) = (d.exec.clone(), d.file.clone(), d.path.clone(), d.env.clone());
        let key = path.clone();
        let handle = RT.spawn(async move {
            let cx = http_exec::Context { path: &path, file: &file, env: &env, overrides: &overrides };
            exec.run(&cx, index).await
        });
        let abort = AbortOnDrop(handle.abort_handle());
        static RUN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = RUN_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        d.status.insert(request_line, Status::Running);
        let task = cx.spawn(async move |this, cx| {
            let _abort = abort;
            let status = match handle.await {
                Ok(Ok(ex)) => Status::Done(Arc::new(ex)),
                Ok(Err(e)) => Status::Failed(e.to_string()),
                Err(e) => Status::Failed(e.to_string()),
            };
            this.update(cx, |this, cx| {
                this.auth_notice = None;
                // The block's line now: edits above may have moved it since the run started.
                if let Some(d) = this.docs.iter_mut().find(|d| d.path == key)
                    && let Some(line) = d.tasks.iter().find(|(_, (t, _))| *t == id).map(|(l, _)| *l)
                {
                    d.status.insert(line, status);
                }
                if this.show_history {
                    this.reload_history();
                }
                cx.notify();
            })
            .ok();
            if let Some(done) = done {
                done.send(()).ok();
            }
        });
        d.tasks.insert(request_line, (id, task));
        cx.notify();
    }

    /// The Send button after a request line (`Doc::send_buttons`): run it, or stop it if running.
    fn send_or_cancel(&mut self, path: &Path, line: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.docs.iter().position(|d| *d.path == path) else { return };
        if self.docs[ix].running_lines().contains(&line) {
            self.cancel(ix, line, cx);
        } else {
            // Also puts the cursor there: the response panel shows the request under it.
            self.go_to(path.to_path_buf(), line, true, window, cx);
        }
    }

    fn cancel(&mut self, ix: usize, request_line: usize, cx: &mut Context<Self>) {
        if let Some(d) = self.docs.get_mut(ix) {
            d.tasks.remove(&request_line); // dropping the task cancels it
            d.status.remove(&request_line);
        }
        cx.notify();
    }

    /// Cmd+V: a curl command becomes a request block, anything else pastes as usual.
    // ponytail: one Cmd+Z undoes the whole conversion (spec wants substitutions undone first).
    fn smart_paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = cx.read_from_clipboard().and_then(|c| c.text());
        // Only the request editor converts; the read-only response editors ignore Paste anyway.
        let in_editor = self.settings.settings.curl.auto_convert_on_paste
            && self.doc().is_some_and(|d| d.editor.focus_handle(cx).is_focused(window));
        if !(in_editor && text.is_some_and(|t| http_curl::is_curl(&t) && self.insert_curl(&t, window, cx))) {
            window.dispatch_action(Box::new(gpui_component::input::Paste), cx);
        }
    }

    fn paste_curl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = cx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
        if !self.insert_curl(&text, window, cx) {
            window.push_notification("No cURL command in the clipboard", cx);
        }
    }

    /// Every curl command in `text` → blocks, inserted after the block under the cursor
    /// (or at the cursor outside blocks). Known variable values become `{{name}}`.
    fn insert_curl(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(d) = self.doc() else { return false };
        let dir = d.path.parent().unwrap_or(Path::new("."));
        let vars = http_env::known_values(&d.file, &d.env, dir);
        let curl = &self.settings.settings.curl;
        let strip: Vec<&str> = curl.strip_headers.iter().map(String::as_str).collect();
        let opts = http_curl::Options { vars: &vars, keep_original: curl.keep_original_as_comment, strip_headers: &strip, ..Default::default() };
        let Ok(blocks) = http_curl::import_all(text, &opts) else { return false };
        let blocks = blocks.join("\n");
        let block_end = d.cursor_request(cx).map(|r| *r.lines.end() - 1);
        d.editor.clone().update(cx, |s, cx| {
            let insert = match block_end {
                Some(row) => {
                    let (start, end) = (s.text().line_start_offset(row), s.text().line_end_offset(row));
                    let blank = s.text().slice(start..end).to_string().trim().is_empty();
                    let pos = s.text().offset_to_position(end);
                    s.set_cursor_position(pos, window, cx);
                    // Trailing newline keeps a blank line before the next `###`.
                    format!("{}{}\n", if blank { "\n" } else { "\n\n" }, blocks.trim_end())
                }
                None => blocks,
            };
            s.insert(insert, window, cx);
        });
        true
    }

    /// Cmd+I: pick files in the system dialog and attach each to the request under the cursor
    /// (a multipart part, or a raw `< file` body — see `attach`).
    fn insert_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.doc().filter(|d| d.http) else { return };
        let (editor, dir) = (d.editor.clone(), d.path.parent().unwrap_or(Path::new(".")).to_path_buf());
        let picked = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("Insert".into()) });
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(files))) = picked.await else { return };
            editor
                .update_in(cx, |s, window, cx| {
                    if !attach::attach_files(s, &files, &dir, window, cx) {
                        window.push_notification("Put the cursor in a request to attach a file", cx);
                    }
                })
                .ok();
        })
        .detach();
    }

    /// Cmd+Shift+C: variables substituted; falls back to the raw block when a referenced
    /// response is not cached yet.
    fn copy_as_curl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.doc() else { return };
        let Some(index) = d.cursor_request(cx).and_then(|r| d.file.requests.iter().position(|x| x.request_line == r.request_line))
        else {
            return;
        };
        let req = &d.file.requests[index];
        let overrides = HashMap::new();
        let ctx = http_exec::Context { path: &d.path, file: &d.file, env: &d.env, overrides: &overrides };
        let (cmd, note) = match d.exec.prepare(&ctx, index) {
            Ok(sent) => (http_curl::export(&sent, req), "Copied as cURL".to_string()),
            Err(e) => (http_curl::export_raw(req), format!("Copied as cURL without substitution: {e}")),
        };
        cx.write_to_clipboard(ClipboardItem::new_string(cmd));
        window.push_notification(note, cx);
    }

    fn status_color(&self, code: u16, cx: &App) -> Hsla {
        match code {
            200..=299 => cx.theme().success,
            300..=499 => cx.theme().warning,
            _ => cx.theme().danger,
        }
    }

    // ---- center ----

    /// Tab `ix` runs with the environment its `# @env` line names now.
    fn refresh_env(&mut self, ix: usize, cx: &mut Context<Self>) {
        let name = self.docs[ix].file.env.clone();
        let exec = self.executor(name.as_deref());
        self.docs[ix].set_env(env_view(name), exec, cx);
        cx.notify();
    }

    /// The env files changed: every request tab re-reads its environment.
    fn reload_envs(&mut self, cx: &mut Context<Self>) {
        for ix in 0..self.docs.len() {
            if self.docs[ix].http {
                self.refresh_env(ix, cx);
            }
        }
    }

    /// Run the current file with `name` (`None` = Shared only): writes its `# @env` first
    /// line, as an undoable edit; the reparse switches the environment.
    fn select_env(&mut self, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.doc().filter(|d| d.http) else { return };
        d.editor.clone().update(cx, |s, cx| {
            let (range, text) = http_syntax::env_edit(&s.value(), name.as_deref());
            let rope = s.text();
            let range = lsp_types::Range::new(rope.offset_to_position(range.start), rope.offset_to_position(range.end));
            s.apply_lsp_edits(&vec![lsp_types::TextEdit { range, new_text: text }], window, cx);
        });
    }

    /// The Format button and Shift+Alt+F: re-indents the JSON bodies of the requests the
    /// selection touches (Cmd+A first for the whole file), else of the request under the cursor,
    /// as one undoable edit.
    fn format_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.doc().filter(|d| d.http) else { return };
        let edit = d.editor.read(cx);
        let (text, rope, sel) = (edit.value(), edit.text().clone(), edit.selected_range());
        let line = |offset: usize| rope.offset_to_position(offset).line as usize + 1;
        let cursor = edit.cursor_position().line as usize + 1;
        let lines = if sel.is_empty() { cursor..=cursor } else { line(sel.start)..=line(sel.end) };
        let Some((range, new)) = http_syntax::format_bodies(&text, &d.file, lines) else {
            window.push_notification("Nothing to format: only JSON bodies are formatted, and these are formatted already.", cx);
            return;
        };
        d.editor.clone().update(cx, |s, cx| {
            let range = lsp_types::Range::new(rope.offset_to_position(range.start), rope.offset_to_position(range.end));
            s.apply_lsp_edits(&vec![lsp_types::TextEdit { range, new_text: new }], window, cx);
        });
    }

    /// "New Environment…": a `respite-<name>.json` in the env folder, named in the save dialog.
    fn new_environment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dir = workspace::env_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            window.push_notification(format!("{}: {e}", dir.display()), cx);
            return;
        }
        let picked = cx.prompt_for_new_path(&dir, Some("respite-staging.json"));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = picked.await else { return };
            this.update_in(cx, |this, window, cx| {
                // Only that name makes it an environment; anything else would be skipped.
                if !workspace::is_env_file(&path) {
                    window.push_notification("Name it respite-<environment>.json", cx);
                    return;
                }
                if let Err(e) = create_env_file(&path) {
                    window.push_notification(format!("{}: {e}", path.display()), cx);
                    return;
                }
                this.open(path, None, window, cx);
                this.reload_envs(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Cmd+Alt+E: Shared → first → … → last → Shared.
    fn next_env(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.doc().filter(|d| d.http) else { return };
        let (names, current) = (d.env_names.clone(), d.env_name.clone());
        let next = match current.as_ref().and_then(|n| names.iter().position(|x| x == n)) {
            None => names.first().cloned(),
            Some(i) => names.get(i + 1).cloned(),
        };
        let label = next.clone().unwrap_or_else(|| SHARED.into());
        self.select_env(next, window, cx);
        window.push_notification(format!("Environment: {label}"), cx);
    }

    /// Top-right "Run with" picker for the current file; red when the environment looks like
    /// production. Picking one writes the file's `# @env` line.
    fn env_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(d) = self.doc().filter(|d| d.http) else { return div().into_any_element() };
        let (names, current) = (d.env_names.clone(), d.env_name.clone());
        let prod = current.as_deref().is_some_and(|n| self.settings.settings.env.is_prod(n));
        let label = current.clone().unwrap_or_else(|| SHARED.into());
        let view = cx.entity().downgrade();
        Button::new("env-picker")
            .icon(IconName::Globe)
            .label(label)
            .dropdown_caret(true)
            .small()
            .when(prod, |b| b.danger())
            .when(!prod, |b| b.ghost())
            .dropdown_menu(move |menu, _, _| {
                let pick = |name: Option<String>| {
                    let view = view.clone();
                    move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                        view.update(cx, |this, cx| this.select_env(name.clone(), window, cx)).ok();
                    }
                };
                // Env files (read only when the menu opens).
                let files = Environments::load(&[]).paths();
                // A pencil after each environment opens its file (creating it first). It runs
                // before the row's own click (inner first), which then closes the menu without
                // switching environments.
                let editing = Rc::new(std::cell::Cell::new(false));
                let row = |label: String, name: Option<String>| {
                    let file = Some(env_file(name.as_deref()));
                    let (view, editing, on_row) = (view.clone(), editing.clone(), pick(name.clone()));
                    let editing_row = editing.clone();
                    PopupMenuItem::element(move |_, cx| {
                        let (view, editing, file) = (view.clone(), editing.clone(), file.clone());
                        h_flex().w_full().justify_between().gap_3().child(label.clone()).when_some(file, |el, file| {
                            el.child(
                                div()
                                    .id("edit-env")
                                    .px_1()
                                    .rounded_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .hover(|s| s.text_color(cx.theme().foreground))
                                    // Lucide's pencil, embedded: the bundled assets only hold `IconName` icons.
                                    .child(Icon::default().data(include_bytes!("../assets/pencil.svg")).size(cx.theme().font_size * 0.9))
                                    .on_click(move |_, window, cx| {
                                        editing.set(true);
                                        if let Err(e) = create_env_file(&file) {
                                            window.push_notification(format!("{}: {e}", file.display()), cx);
                                            return;
                                        }
                                        view.update(cx, |this, cx| this.open(file.clone(), None, window, cx)).ok();
                                    }),
                            )
                        })
                    })
                    .checked(current == name)
                    .on_click(move |e, window, cx| {
                        if !editing_row.replace(false) {
                            on_row(e, window, cx);
                        }
                    })
                };
                let mut menu = menu.item(row(SHARED.into(), None)).separator();
                if names.is_empty() {
                    menu = menu.label("No other environments");
                }
                menu = names.iter().fold(menu, |menu, n| menu.item(row(n.clone(), Some(n.clone()))));
                menu = menu.separator();
                for p in files {
                    let shown = p.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                    let view = view.clone();
                    menu = menu.item(PopupMenuItem::new(format!("Edit {shown}")).on_click(move |_, window, cx| {
                        view.update(cx, |this, cx| this.open(p.clone(), None, window, cx)).ok();
                    }));
                }
                let view = view.clone();
                menu.item(PopupMenuItem::new("New Environment…").on_click(move |_, window, cx| {
                    view.update(cx, |this, cx| this.new_environment(window, cx)).ok();
                }))
            })
            .into_any_element()
    }

    /// Open files as rounded buttons on the window background; the current one is raised with a
    /// fill and a hairline border. The close button shows on the current or hovered tab, the
    /// unsaved dot always.
    fn tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let (muted, fg, hover_bg, raised, border, row_bg) = (t.muted_foreground, t.foreground, t.list_hover, t.secondary, t.border, t.sidebar);
        // Sized from the interface font, so the tabs keep up with the label.
        let fs = t.font_size;
        let tabs = self.docs.iter().enumerate().map(|(i, d)| {
            let current = self.current == Some(i);
            // A clean background tab keeps no room for its close button: the button shows over
            // the tab's right end on hover.
            let floating = !current && !d.dirty;
            let group: SharedString = format!("doc-tab-{i}").into();
            // An icon, not a `×` glyph: the glyph sits small and low next to the label.
            let close = div()
                .id(("close", i))
                .size(fs * 1.4)
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .text_color(muted)
                .hover(move |s| s.text_color(fg).bg(hover_bg))
                .map(|el| match d.dirty {
                    true => el.child(div().size(fs * 0.5).rounded_full().bg(muted)),
                    false => el.child(Icon::new(IconName::Close).size(fs)),
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.close(i, window, cx);
                }));
            // Over the label's end: backed by the row and the hovered tab colour, so the text under it is hidden.
            let close = match floating {
                false => close.into_any_element(),
                true => div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right_1()
                    .flex()
                    .items_center()
                    .opacity(0.)
                    .group_hover(group.clone(), |s| s.opacity(1.))
                    .child(div().rounded_sm().bg(row_bg).child(div().rounded_sm().bg(hover_bg).child(close)))
                    .into_any_element(),
            };
            div()
                .id(("doc-tab", i))
                .group(group)
                .relative()
                .flex_none()
                .h(fs * 2.3)
                .pl_3()
                .map(|el| if floating { el.pr_3() } else { el.pr_1() })
                .flex()
                .items_center()
                .gap_1()
                .rounded_lg()
                .border_1()
                .map(|el| match current {
                    true => el.bg(raised).border_color(border).text_color(fg),
                    false => el.border_color(gpui::transparent_black()).text_color(muted).hover(move |s| s.bg(hover_bg).text_color(fg)),
                })
                .on_click(cx.listener(move |this, _, window, cx| this.select(i, window, cx)))
                .child(d.name())
                .child(close)
        });
        // ponytail: no scroll-into-view for the current tab; add when many open files hide it.
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .pr_1()
            .pb_1()
            .child(div().id("docs").flex_1().min_w_0().flex().gap_1().overflow_x_scroll().children(tabs))
            .into_any_element()
    }

    /// The file's toolbar, over its editor and response: Run on the left, the environment
    /// picker on the right. The tab above names the file, so the bar doesn't.
    fn toolbar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.doc()?;
        let run = d.http.then(|| self.run_button(cx));
        Some(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .children(run)
                .child(div().flex_1())
                .children(d.http.then(|| {
                    Button::new("format")
                        .icon(Icon::default().data(include_bytes!("../assets/wand-sparkles.svg")))
                        .ghost()
                        .small()
                        .tooltip("Format the JSON body of the request or the selection (Shift+Alt+F)")
                        .on_click(cx.listener(|this, _, window, cx| this.format_current(window, cx)))
                }))
                .child(self.env_picker(cx))
                .into_any_element(),
        )
    }

    /// The left (or top) side of the file's card: its editor, the History page, or a hint.
    fn editor_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.show_history {
            return self.history_page(cx).into_any_element();
        }
        let body = match self.doc() {
            Some(d) => div()
                .flex_1()
                .min_h_0()
                .relative()
                .child(Editor::new(&d.editor).size_full().bordered(false))
                .child(d.block_tint())
                .when(d.http && self.settings.settings.editor.send_button, |el| el.child(d.send_buttons(cx.entity().downgrade()))),
            None => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .child("Open a file from the sidebar"),
        };
        body.into_any_element()
    }

    /// The tabs on top; under them one card for the current file: toolbar, then the editor and
    /// the response panel.
    fn workspace(&mut self, focused: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tabs = (!self.docs.is_empty()).then(|| self.tabs(cx));
        let body = self.editor_body(cx);
        let split = self.editor_and_response(body, window, cx);
        let toolbar = (!self.show_history).then(|| self.toolbar(cx)).flatten();
        let card = card(focused, cx).children(toolbar).child(div().flex_1().min_h_0().child(split));
        div().size_full().p_1().flex().flex_col().children(tabs).child(card).into_any_element()
    }

}

/// Env files (and their mtimes) in the env folder.
fn env_stamp() -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
    let mut out: Vec<_> = std::fs::read_dir(workspace::env_dir())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| workspace::is_env_file(p))
        .map(|p| {
            let t = doc::mtime(&p);
            (p, t)
        })
        .collect();
    out.sort();
    out
}

/// A panel on the window background: rounded, hairline border, ring colour while it has focus.
fn card(focused: bool, cx: &App) -> Div {
    let t = cx.theme();
    div()
        .flex_1()
        .min_h_0()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .rounded_lg()
        .border_1()
        .border_color(if focused { t.ring } else { t.border })
        .bg(t.background)
}

/// Panel groups without a painted divider: the gap between cards is the drag area.
fn invisible_dividers(group: gpui_component::resizable::ResizablePanelGroup) -> gpui_component::resizable::ResizablePanelGroup {
    group.with_handle_appearance(std::rc::Rc::new(|_: &gpui_base::ResizeHandleContext, _: &mut Window, _: &mut App| {
        Some(div().into_any_element())
    }))
}

/// Scroll so 0-based `line` sits mid-viewport, unless it's already well inside it (the editor
/// alone only scrolls it into view, onto the bottom row). A just-opened editor has no layout
/// yet: `retry` waits one frame for it.
fn center_line(editor: Entity<EditorState>, line: usize, retry: bool, window: &mut Window, cx: &mut App) {
    let done = editor.update(cx, |s, cx| {
        let (Some(lh), Some(bounds)) = (s.line_height(), s.text_bounds()) else { return false };
        let row = s.display_map().buffer_line_to_display_row(line);
        if s.visible_row_range().is_some_and(|r| r.start + 2 < row && row + 3 < r.end) {
            return true;
        }
        let y = (bounds.size.height - lh) / 2. - lh * row as f32;
        s.set_scroll_offset(point(px(0.), y.min(px(0.))), cx);
        true
    });
    if !done && retry {
        window.on_next_frame(move |window, cx| center_line(editor, line, false, window, cx));
    }
}

fn size_label(n: usize) -> String {
    match n {
        n if n < 1024 => format!("{n} B"),
        n if n < 1024 * 1024 => format!("{:.1} KB", n as f64 / 1024.),
        n => format!("{:.1} MB", n as f64 / 1024. / 1024.),
    }
}

impl Respite {
    /// Editor and response side by side or stacked (`split`, Cmd+\), sized by `split_ratio`;
    /// dragging the divider saves the new ratio. Cmd+J hides the response.
    fn editor_and_response(&self, center: AnyElement, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let s = &self.settings.settings;
        let vertical = s.split == respite_settings::Split::Vertical;
        let ratio = s.split_ratio.clamp(0.2, 0.8);
        // Initial sizes only: the group keeps what the user drags. A separate id per
        // orientation gives a switch fresh sizes.
        let vp = window.viewport_size();
        let total = if vertical { vp.height - px(40.) } else { vp.width - if self.sidebar { px(260.) } else { px(0.) } };
        // Both sides share the file's card: a painted hairline divides them.
        let group = if vertical { v_resizable("split-v") } else { h_resizable("split-h") };
        let (view, open) = (cx.entity().downgrade(), self.response_open);
        // Room on both sides of the divider, so neither side's content runs up to the line.
        let gap = px(8.);
        let response = div().size_full().flex().flex_col().overflow_hidden().map(|d| if vertical { d.pt(gap) } else { d.pl(gap) }).child(self.response_panel(cx));
        group
            .on_resize(move |state, window, cx| {
                let sizes = state.read(cx).sizes().clone();
                if !open || sizes.len() != 2 || sizes[0] + sizes[1] <= px(0.) {
                    return;
                }
                let r = ((sizes[0] / (sizes[0] + sizes[1])) * 100.).round() / 100.;
                view.update(cx, |this, cx| this.set("split_ratio", serde_json::json!(r), window, cx)).ok();
            })
            .child(resizable_panel().size(total * ratio).child(div().size_full().flex().flex_col().overflow_hidden().when(open, |d| if vertical { d.pb(gap) } else { d.pr(gap) }).child(center)))
            .child(resizable_panel().size(total * (1. - ratio)).visible(self.response_open).child(response))
            .into_any_element()
    }
}

impl Render for Respite {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_response(window, cx);
        if window.focused(cx).is_none() {
            window.focus(&self.focus, cx);
        }
        let sidebar = div().size_full().p_1().child(card(false, cx).child(self.sidebar(cx)));
        let editor_focused = self.doc().is_some_and(|d| d.editor.focus_handle(cx).contains_focused(window, cx));
        let workspace = self.workspace(editor_focused, window, cx);
        div()
            .key_context("Respite")
            .track_focus(&self.focus)
            .size_full()
            .p_1()
            // The sidebar, the editor and the response float on it as cards.
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().foreground)
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<ExternalPaths>, _, cx| this.dragged = Some(e.drag(cx).paths().to_vec())))
            .child(self.file_drop(cx))
            .on_action(cx.listener(|this, _: &RunRequest, window, cx| {
                if let (Some(ix), Some(line)) = (this.current, this.doc().and_then(|d| d.cursor_request(cx)).map(|r| r.request_line)) {
                    this.send(ix, vec![line], window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RunAll, window, cx| {
                if let Some(ix) = this.current {
                    let lines = this.docs[ix].file.requests.iter().map(|r| r.request_line).collect();
                    this.send(ix, lines, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RunSelected, window, cx| {
                if let Some(ix) = this.current {
                    let lines = this.selected_requests(ix, cx);
                    this.send(ix, lines, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RepeatLast, window, cx| {
                let Some((path, lines)) = this.last_run.clone() else {
                    window.push_notification("Nothing sent yet", cx);
                    return;
                };
                if let Some(ix) = this.open(path, None, window, cx) {
                    this.send(ix, lines, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CancelRequests, _, cx| this.cancel_all(cx)))
            // Cmd+.: a running request is cancelled; otherwise the editor's quick fixes open.
            .on_action(cx.listener(|this, _: &QuickFix, window, cx| {
                if this.running() {
                    this.cancel_all(cx);
                } else {
                    window.dispatch_action(Box::new(gpui_component::input::ToggleCodeActions), cx);
                }
            }))
            // Esc reaches here only when the editor had nothing of its own to close.
            // ponytail: Esc that closes the completion menu also gets here (the menu propagates it).
            .on_action(cx.listener(|this, _: &gpui_component::input::Escape, _, cx| {
                if this.running() {
                    this.cancel_all(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RenameSymbol, window, cx| this.rename_symbol(window, cx)))
            .on_action(cx.listener(|this, _: &ExpandTemplate, window, cx| this.tab(window, cx)))
            .on_action(cx.listener(|this, _: &GoToWorkspaceRequest, window, cx| this.pick_workspace_request(window, cx)))
            .on_action(cx.listener(|this, _: &FocusEditor, window, cx| {
                if let Some(d) = this.doc() {
                    d.editor.update(cx, |s, cx| s.focus(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &FocusResponse, window, cx| {
                let view = if this.tab == 0 { &this.resp_body } else { &this.resp_meta };
                view.update(cx, |s, cx| s.focus(window, cx));
            }))
            // Ctrl+Tab cycles in most-recently-used order while Ctrl is held; letting go commits.
            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, _, _| {
                if this.tab_cycle.is_some() && !ev.modifiers.modified() {
                    this.tab_cycle = None;
                    this.touch_mru();
                }
            }))
            .on_action(cx.listener(|this, _: &GoToFile, window, cx| this.pick_file(window, cx)))
            .on_action(cx.listener(|this, _: &GoToRequest, window, cx| this.pick_request(window, cx)))
            .on_action(cx.listener(|this, _: &CommandPalette, window, cx| this.pick_command(commands(), window, cx)))
            .on_action(cx.listener(|this, _: &PrevRequest, window, cx| this.step_request(false, window, cx)))
            .on_action(cx.listener(|this, _: &NextRequest, window, cx| this.step_request(true, window, cx)))
            .on_action(cx.listener(|this, _: &SmartPaste, window, cx| this.smart_paste(window, cx)))
            .on_action(cx.listener(|this, _: &PasteCurl, window, cx| this.paste_curl(window, cx)))
            .on_action(cx.listener(|this, _: &InsertFile, window, cx| this.insert_file(window, cx)))
            .on_action(cx.listener(|this, _: &CopyAsCurl, window, cx| this.copy_as_curl(window, cx)))
            .on_action(cx.listener(|this, _: &FormatRequest, window, cx| this.format_current(window, cx)))
            .on_action(cx.listener(|this, _: &SaveFile, window, cx| this.save(window, cx)))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                if let Some(ix) = this.current {
                    this.close(ix, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &AddFiles, window, cx| this.add_files(window, cx)))
            .on_action(cx.listener(|this, _: &Import, window, cx| this.import(window, cx)))
            .on_action(cx.listener(|this, _: &NextEnvironment, window, cx| this.next_env(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleHistory, _, cx| this.toggle_history(cx)))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| this.open_settings(window, cx)))
            .on_action(cx.listener(|this, _: &ShowHelp, window, cx| this.show_help(window, cx)))
            .on_action(cx.listener(|_, _: &About, window, cx| show_about(window, cx)))
            .on_action(cx.listener(|this, _: &ClearAuthTokens, window, cx| {
                this.executors.values().for_each(|e| e.clear_tokens());
                window.push_notification("OAuth 2.0 tokens of this environment cleared", cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.sidebar = !this.sidebar;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.next_tab(window, cx)))
            .on_action(cx.listener(|this, _: &CopyJsonPath, window, cx| this.copy_json_path(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleResponse, _, cx| {
                this.response_open = !this.response_open;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleSplit, window, cx| {
                use respite_settings::Split;
                let next = if this.settings.settings.split == Split::Vertical { Split::Horizontal } else { Split::Vertical };
                this.set("split", serde_json::json!(next), window, cx);
            }))
            .child(
                invisible_dividers(h_resizable("main"))
                    .child(resizable_panel().size(px(260.)).size_range(px(160.)..px(520.)).visible(self.sidebar).child(sidebar))
                    .child(resizable_panel().child(workspace)),
            )
    }
}

impl Respite {
    /// `.http` / `.rest` dragged in from Finder: listed and opened, like the Files `+`.
    ///
    /// Not `on_drop`: gpui drops it when the last input was a key (a Finder drag doesn't switch
    /// the window to mouse input, so nothing counts as hovered). `on_drag_move` has no hover
    /// check and keeps the paths; a window-wide mouse-up listener takes them.
    fn file_drop(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let this = this.clone();
                // A real mouse down starts some other gesture: a drag that left the window is over.
                window.on_mouse_event({
                    let this = this.clone();
                    move |_: &MouseDownEvent, phase, _, cx| {
                        if phase == DispatchPhase::Capture {
                            this.update(cx, |this, _| this.dragged = None).ok();
                        }
                    }
                });
                window.on_mouse_event(move |_: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || !cx.has_active_drag() {
                        return;
                    }
                    let Some(this) = this.upgrade() else { return };
                    let Some(paths) = this.update(cx, |this, _| this.dragged.take()) else { return };
                    cx.stop_active_drag(window);
                    this.update(cx, |this, cx| this.add_paths(paths, window, cx));
                });
            },
        )
        .absolute()
        .size_0()
    }
}

/// The build number and date are set by `scripts/bundle-macos.sh`; a plain cargo build has none.
fn show_about(window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, _, cx| {
        let muted = cx.theme().muted_foreground;
        // Version and build date are what people open this for: large, in their own box.
        let fact = |label: &'static str, value: String| {
            gpui_component::v_flex()
                .flex_1()
                .items_center()
                .gap_1()
                .child(div().text_sm().text_color(muted).child(label))
                .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child(value))
        };
        let version = env!("CARGO_PKG_VERSION");
        let version = match option_env!("RESPITE_BUILD") {
            Some(build) => format!("{version} ({build})"),
            None => version.to_string(),
        };
        let facts = h_flex()
            .w_full()
            .py_4()
            .rounded(cx.theme().radius)
            .bg(cx.theme().muted)
            .child(fact("Version", version))
            .children(option_env!("RESPITE_BUILD_DATE").map(|date| fact("Build date", date.to_string())));
        let about = gpui_component::v_flex()
            .items_center()
            .text_center()
            .gap_5()
            .py_3()
            .child(div().text_2xl().font_weight(FontWeight::BOLD).child("Respite"))
            .child(
                gpui_component::v_flex()
                    .items_center()
                    .gap_2()
                    .child("A fast, text-first REST client. Requests are plain .http files.")
                    .child(div().text_sm().text_color(muted).child("Desktop app · CLI · MCP server for AI agents"))
                    .child(div().text_sm().text_color(muted).child("Write a request, run it, read the response."))
                    .child(div().text_sm().text_color(muted).child("No forms, no cloud, no lock-in.")),
            )
            .child(facts);
        dialog.title("About Respite").w(px(560.)).child(about).footer(
            h_flex().w_full().justify_end().child(Button::new("about-ok").label("OK").primary().on_click(|_, window, cx| window.close_dialog(cx))),
        )
    });
}

/// macOS menu bar (Linux has none); shortcuts shown come from the keymap.
fn set_menus(cx: &mut App) {
    use gpui_component::input::{Copy, Cut, Paste, Redo, Search, SelectAll, Undo};
    cx.set_menus([
        Menu::new("Respite").items([
            MenuItem::action("About Respite", About),
            MenuItem::separator(),
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Quit Respite", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("Add Files…", AddFiles),
            MenuItem::action("Import…", Import),
            MenuItem::separator(),
            MenuItem::action("Save", SaveFile),
            MenuItem::action("Close Tab", CloseTab),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", SmartPaste, OsAction::Paste),
            MenuItem::action("Paste as Plain Text", Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
            MenuItem::separator(),
            MenuItem::action("Find", Search),
            MenuItem::action("Format", FormatRequest),
            MenuItem::separator(),
            MenuItem::action("Quick Fix…", QuickFix),
            MenuItem::action("Rename…", RenameSymbol),
        ]),
        Menu::new("Request").items([
            MenuItem::action("Run Request", RunRequest),
            MenuItem::action("Run All in File", RunAll),
            MenuItem::action("Run Selected", RunSelected),
            MenuItem::action("Repeat Last", RepeatLast),
            MenuItem::action("Cancel Running", CancelRequests),
            MenuItem::separator(),
            MenuItem::action("Paste cURL", PasteCurl),
            MenuItem::action("Copy as cURL", CopyAsCurl),
            MenuItem::action("Insert File…", InsertFile),
            MenuItem::separator(),
            MenuItem::action("Next Environment", NextEnvironment),
        ]),
        Menu::new("View").items([
            MenuItem::action("History", ToggleHistory),
            MenuItem::action("Toggle Sidebar", ToggleSidebar),
            MenuItem::action("Toggle Response Panel", ToggleResponse),
            MenuItem::action("Toggle Split Orientation", ToggleSplit),
            MenuItem::action("Next Tab", NextTab),
            MenuItem::separator(),
            MenuItem::action("Focus Editor", FocusEditor),
            MenuItem::action("Focus Response", FocusResponse),
        ]),
        Menu::new("Go").items([
            MenuItem::action("Go to File…", GoToFile),
            MenuItem::action("Go to Request…", GoToRequest),
            MenuItem::action("Go to Request in Workspace…", GoToWorkspaceRequest),
            MenuItem::action("Previous Request", PrevRequest),
            MenuItem::action("Next Request", NextRequest),
            MenuItem::separator(),
            MenuItem::action("Command Palette…", CommandPalette),
        ]),
        Menu::new("Help").items([MenuItem::action("Syntax Reference", ShowHelp)]),
    ]);
}

/// What Cmd+Shift+P offers: the menu commands, by their menu names.
fn commands() -> Vec<(&'static str, Box<dyn Action>)> {
    vec![
        ("Run Request", Box::new(RunRequest)),
        ("Run All in File", Box::new(RunAll)),
        ("Run Selected", Box::new(RunSelected)),
        ("Repeat Last", Box::new(RepeatLast)),
        ("Cancel Running", Box::new(CancelRequests)),
        ("Paste cURL", Box::new(PasteCurl)),
        ("Copy as cURL", Box::new(CopyAsCurl)),
        ("Format", Box::new(FormatRequest)),
        ("Insert File…", Box::new(InsertFile)),
        ("Next Environment", Box::new(NextEnvironment)),
        ("Go to File…", Box::new(GoToFile)),
        ("Go to Request…", Box::new(GoToRequest)),
        ("Go to Request in Workspace…", Box::new(GoToWorkspaceRequest)),
        ("Quick Fix…", Box::new(QuickFix)),
        ("Rename…", Box::new(RenameSymbol)),
        ("Focus Editor", Box::new(FocusEditor)),
        ("Focus Response", Box::new(FocusResponse)),
        ("Toggle Response Panel", Box::new(ToggleResponse)),
        ("Toggle Split Orientation", Box::new(ToggleSplit)),
        ("Copy JSON Path", Box::new(CopyJsonPath)),
        ("Previous Request", Box::new(PrevRequest)),
        ("Next Request", Box::new(NextRequest)),
        ("History", Box::new(ToggleHistory)),
        ("Toggle Sidebar", Box::new(ToggleSidebar)),
        ("Next Tab", Box::new(NextTab)),
        ("Save", Box::new(SaveFile)),
        ("Close Tab", Box::new(CloseTab)),
        ("Add Files…", Box::new(AddFiles)),
        ("Import…", Box::new(Import)),
        ("Settings…", Box::new(OpenSettings)),
        ("Syntax Reference", Box::new(ShowHelp)),
        ("Clear OAuth 2.0 Tokens", Box::new(ClearAuthTokens)),
        ("About Respite", Box::new(About)),
        ("Quit Respite", Box::new(Quit)),
    ]
}

/// `respite <command> …` runs the CLI without starting the GUI;
/// `respite [open] [file.http]` opens the GUI (the file joins the sidebar's Files).
fn main() -> std::process::ExitCode {
    if let Some(code) = respite_cli::main_if_cli() {
        return code;
    }
    // `-psn_…` is a process serial number some macOS launches still pass to app bundles.
    let target = std::env::args().skip(1).find(|a| a != "open" && !a.starts_with("-psn_"));
    let cwd = std::env::current_dir().expect("current dir");
    let open = match target.map(|t| std::path::absolute(&t).unwrap_or_else(|_| cwd.join(&t))) {
        Some(p) if p.is_dir() => {
            eprintln!("respite: {} is a folder; open a .http file, or add files from the sidebar", p.display());
            None
        }
        other => other,
    };
    let dir = workspace::collections_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("respite: {}: {e}", dir.display());
    }
    gpui_platform::application().with_assets(gpui_kit_assets::Assets).run(move |cx: &mut App| {
        gpui_component::init(cx); // theme and fonts come from settings (Respite::apply_settings)
        themes::register(cx);
        // Shortcuts themselves are bound by `Respite::apply_settings` (they depend on settings).
        keymap::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(1440.), px(880.)), cx)),
            titlebar: Some(TitlebarOptions { title: Some("Respite".into()), ..Default::default() }),
            ..Default::default()
        };
        let mut view = None;
        let handle = cx
            .open_window(options, |window, cx| {
                let v = cx.new(|cx| Respite::new(open, window, cx));
                view = Some(v.downgrade());
                cx.new(|cx| Root::new(v, window, cx))
            })
            .unwrap();
        let main = handle.window_id();
        // Quit (Cmd+Q, menu) asks about unsaved files in the main window, from any window.
        let view = view.expect("main view");
        cx.on_action(move |_: &Quit, cx| {
            let view = view.clone();
            let asked = handle.update(cx, |_, window, cx| view.update(cx, |this, cx| this.confirm_quit(window, cx)));
            if !matches!(asked, Ok(Ok(()))) {
                cx.quit();
            }
        });
        // Closing the settings window keeps the app running.
        cx.on_window_closed(move |cx, id| {
            if id == main {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
    std::process::ExitCode::SUCCESS
}
