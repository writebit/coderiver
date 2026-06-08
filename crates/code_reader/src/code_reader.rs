//! A fast, read-only code reader built on top of Zed's core crates.
//!
//! This crate provides a minimal application shell that reuses Zed's project,
//! editor and language-server infrastructure to offer two headline features —
//! Go-to-Definition and Find-All-References — plus a few navigation aids
//! (fuzzy file finder, project-wide search, symbol outline, go-to-line and
//! hover documentation). Everything that is not relevant to *reading* code
//! (editing, AI, extensions, terminal, collaboration, debugging) is left out.

mod search_panel;

use std::collections::HashMap;
use std::sync::Arc;

use editor::Editor;
use futures::StreamExt as _;
use futures::future::join;
use gpui::{
    App, ClickEvent, Context, DragMoveEvent, Entity, EventEmitter, FocusHandle, Focusable, Global,
    PathPromptOptions, Render, Task, WeakEntity, Window,
};
use language::{BinaryStatus, LanguageRegistry, LanguageServerName};
use outline_panel::OutlinePanel;
use project::DirectoryLister;
use project_panel::ProjectPanel;
use settings::{DEFAULT_KEYMAP_PATH, KeymapFile};
use ui::{Icon, IconButton, IconName, IconSize, Label, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::dock::{DockPosition, PanelEvent};
use workspace::{
    AppState, HideStatusItem, ItemHandle, Open, OpenOptions, OpenVisible, Pane, Panel,
    StatusItemView, ToggleLeftDock, Workspace,
};

/// Global flag controlling whether opened editors are editable.
///
/// The reader starts *locked* (read-only). Toggling the status-bar lock button
/// flips this and re-applies the read-only state to every open editor.
#[derive(Clone, Copy, Default)]
struct EditLock {
    unlocked: bool,
}

impl Global for EditLock {}

/// Whether editing is currently unlocked. Defaults to `false` (locked).
fn is_unlocked(cx: &App) -> bool {
    cx.try_global::<EditLock>()
        .is_some_and(|lock| lock.unlocked)
}

/// Registers global actions that are not tied to a specific workspace.
pub fn init(cx: &mut App) {
    // Start locked: editors opened by the reader are read-only until the user
    // clicks the status-bar lock button.
    cx.set_global(EditLock::default());
    cx.on_action(|_: &zed_actions::Quit, cx| cx.quit());
}

/// Binds the bundled default keymap.
///
/// We deliberately load Zed's full default keymap with
/// [`KeymapFile::load_asset_allow_partial_failure`]: the read-only reader only
/// registers a subset of Zed's actions, so any binding that references an action
/// from an excluded crate (terminal, agent, git authoring, …) is simply skipped
/// instead of aborting the whole keymap load.
pub fn load_keymap(cx: &mut App) {
    match KeymapFile::load_asset_allow_partial_failure(DEFAULT_KEYMAP_PATH, cx) {
        Ok(bindings) => cx.bind_keys(bindings),
        Err(error) => log::error!("failed to load default keymap: {error:#}"),
    }
}

/// Sets up every workspace window as it is created: wires the panels we keep and
/// enforces read-only mode on every opened buffer.
pub fn initialize_workspace(_app_state: Arc<AppState>, cx: &mut App) {
    cx.observe_new(move |workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };

        let workspace_handle = cx.entity();

        // Handle "Open Project" (the `workspace::Open` action, e.g. the button on
        // the welcome screen) ourselves, opening the chosen folder in the *current*
        // window. The default handler in `workspace::init` routes empty (welcome)
        // windows through the multi-workspace/new-window machinery, which — because
        // the reader's welcome screen is a placeholder with no worktrees or open
        // items — is not recognized as a reusable window and so spawns a second,
        // empty window. Registering at the workspace level intercepts the action
        // before that global handler runs. This mirrors drag-and-drop, which adds
        // the folder to the current project via `Workspace::open_paths`.
        workspace.register_action(|workspace, _: &Open, window, cx| {
            let lister =
                DirectoryLister::Local(workspace.project().clone(), workspace.app_state().fs.clone());
            let paths = workspace.prompt_for_open_path(
                PathPromptOptions {
                    files: true,
                    directories: true,
                    multiple: true,
                    prompt: None,
                },
                lister,
                window,
                cx,
            );
            cx.spawn_in(window, async move |workspace, cx| {
                let Some(paths) = paths.await.log_err().flatten() else {
                    return;
                };
                let Some(task) = workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.open_paths(
                            paths,
                            OpenOptions {
                                visible: Some(OpenVisible::All),
                                ..Default::default()
                            },
                            None,
                            window,
                            cx,
                        )
                    })
                    .log_err()
                else {
                    return;
                };
                task.await;
            })
            .detach();
        });

        // Make every editor opened as a workspace item honor the lock state
        // (read-only while locked). We hook `ItemAdded` rather than observing all
        // `Editor`s, because single-line input editors (search box, file finder,
        // go-to-line, command palette) are *not* workspace items and must stay
        // editable. A local project is editable by default — `Project::is_read_only`
        // only reports true for collab/remote guests — so enforcement happens here.
        cx.subscribe_in(
            &workspace_handle,
            window,
            |workspace, _, event, window, cx| match event {
                workspace::Event::ItemAdded { item } => {
                    if let Some(editor) = item.downcast::<Editor>() {
                        let read_only = !is_unlocked(cx);
                        editor.update(cx, |editor, _cx| editor.set_read_only(read_only));
                    }
                }
                // New panes need the search toolbar items wired up too.
                workspace::Event::PaneAdded(pane) => initialize_pane(workspace, pane, window, cx),
                _ => {}
            },
        )
        .detach();

        // Wire the buffer/project search bars into the initial pane's toolbar so
        // that in-file search and project-wide search render their query inputs.
        let active_pane = workspace.active_pane().clone();
        initialize_pane(workspace, &active_pane, window, cx);

        // Add the lock toggle and the language-server status indicator to the
        // left of the status bar.
        let lock_button = cx.new(|_| LockButton::new(workspace_handle.downgrade()));
        let languages = workspace.project().read(cx).languages().clone();
        let lsp_status = cx.new(|cx| LspStatusItem::new(languages, cx));
        let status_bar = workspace.status_bar().clone();
        status_bar.update(cx, |status_bar, cx| {
            status_bar.add_left_item(lock_button, window, cx);
            status_bar.add_left_item(lsp_status, window, cx);
        });

        // Reveal the project tree whenever a folder is added to the project (at
        // startup, via drag-and-drop, or the "Add Folder to Project" action), so
        // the newly added worktree is immediately visible.
        let project = workspace.project().clone();
        cx.subscribe_in(
            &project,
            window,
            |workspace, _project, event, window, cx| {
                if let project::Event::WorktreeAdded(_) = event {
                    workspace.open_panel::<NavPanel>(window, cx);
                }
            },
        )
        .detach();

        initialize_panels(window, cx).detach();

        // Install the right-dock "Search on Selection" panel.
        let project = workspace.project().clone();
        let search_panel = cx.new(|cx| {
            search_panel::SearchPanel::new(workspace_handle.downgrade(), project, window, cx)
        });
        workspace.add_panel(search_panel, window, cx);
    })
    .detach();
}

/// Adds the search toolbar items to a pane. The project-wide search query input
/// and options are rendered by [`ProjectSearchBar`], so without it "Search
/// Project" opens an empty, non-functional view. [`BufferSearchBar`] likewise
/// backs in-file search.
fn initialize_pane(
    workspace: &Workspace,
    pane: &Entity<Pane>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let languages = workspace.project().read(cx).languages().clone();
    pane.update(cx, |pane, cx| {
        pane.toolbar().update(cx, |toolbar, cx| {
            let buffer_search_bar =
                cx.new(|cx| search::BufferSearchBar::new(Some(languages.clone()), window, cx));
            toolbar.add_item(buffer_search_bar, window, cx);
            let project_search_bar = cx.new(|_| search::project_search::ProjectSearchBar::new());
            toolbar.add_item(project_search_bar, window, cx);
        });
    });
}

/// Loads the project panel (file tree) and outline panel and installs them,
/// side by side, as a single [`NavPanel`] in the left dock.
fn initialize_panels(window: &mut Window, cx: &mut Context<Workspace>) -> gpui::Task<()> {
    cx.spawn_in(window, async move |workspace_handle, cx| {
        // Load both panels concurrently, then combine them into one container.
        let (project_panel, outline_panel) = join(
            ProjectPanel::load(workspace_handle.clone(), cx.clone()),
            OutlinePanel::load(workspace_handle.clone(), cx.clone()),
        )
        .await;

        let (Some(project_panel), Some(outline_panel)) =
            (project_panel.log_err(), outline_panel.log_err())
        else {
            return;
        };

        workspace_handle
            .update_in(cx, |workspace, window, cx| {
                let nav_panel = cx.new(|cx| NavPanel::new(project_panel, outline_panel, cx));
                workspace.add_panel(nav_panel, window, cx);
            })
            .log_err();
    })
}

/// Marker payload for a drag of the divider between the two navigator panes.
#[derive(Clone)]
struct NavDivider;

/// A composite left-dock panel that shows the project tree and the symbol
/// outline side by side, each independently visible.
///
/// A Zed dock only ever renders its single *active* panel, so two panels docked
/// together are mutually exclusive — selecting one hides the other. To keep both
/// navigation panels on screen at once we wrap them in this container, which
/// lays them out horizontally (project tree on the left, outline on the right)
/// with a draggable divider between them. The container itself is the panel that
/// lives in the left dock.
struct NavPanel {
    project_panel: Entity<ProjectPanel>,
    outline_panel: Entity<OutlinePanel>,
    focus_handle: FocusHandle,
    /// Fraction of the panel's width given to the project tree (clamped 0.1–0.9).
    project_ratio: f32,
}

impl NavPanel {
    fn new(
        project_panel: Entity<ProjectPanel>,
        outline_panel: Entity<OutlinePanel>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            project_panel,
            outline_panel,
            focus_handle: cx.focus_handle(),
            project_ratio: 0.5,
        }
    }

    /// The thin, draggable divider rendered between the two panes. Dragging it
    /// emits [`NavDivider`]; the parent's `on_drag_move` handler updates the
    /// split ratio.
    fn render_divider(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .id("nav-divider")
            .relative()
            .h_full()
            .flex_shrink_0()
            .w(px(1.))
            .bg(cx.theme().colors().border)
            .child(
                div()
                    .id("nav-divider-handle")
                    .absolute()
                    .top_0()
                    .left(px(-3.))
                    .w(px(6.))
                    .h_full()
                    .cursor_col_resize()
                    .occlude()
                    .on_drag(NavDivider, |_, _, _, cx| cx.new(|_| gpui::Empty)),
            )
    }
}

impl Focusable for NavPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for NavPanel {}

impl Render for NavPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let project_ratio = self.project_ratio;
        h_flex()
            .id("nav-panel")
            .size_full()
            .track_focus(&self.focus_handle)
            .on_drag_move::<NavDivider>(cx.listener(
                |this, event: &DragMoveEvent<NavDivider>, _window, cx| {
                    let bounds = event.bounds;
                    let width = bounds.right() - bounds.left();
                    if width > px(0.) {
                        let ratio = (event.event.position.x - bounds.left()) / width;
                        this.project_ratio = ratio.clamp(0.1, 0.9);
                        cx.notify();
                    }
                },
            ))
            .child(
                div()
                    .h_full()
                    .min_w_0()
                    .overflow_hidden()
                    .flex_basis(relative(project_ratio))
                    .child(self.project_panel.clone()),
            )
            .child(self.render_divider(cx))
            .child(
                div()
                    .h_full()
                    .min_w_0()
                    .overflow_hidden()
                    .flex_basis(relative(1.0 - project_ratio))
                    .child(self.outline_panel.clone()),
            )
    }
}

impl Panel for NavPanel {
    fn persistent_name() -> &'static str {
        "Navigator"
    }

    fn panel_key() -> &'static str {
        "NavigatorPanel"
    }

    // The container is purpose-built for the left dock; it cannot be moved.
    fn position(&self, _window: &Window, _cx: &App) -> DockPosition {
        DockPosition::Left
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Left
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

    // Default to the combined natural width of the two child panels.
    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        self.project_panel.read(cx).default_size(window, cx)
            + self.outline_panel.read(cx).default_size(window, cx)
    }

    fn icon(&self, _window: &Window, _cx: &App) -> Option<IconName> {
        Some(IconName::FileTree)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Project & Outline")
    }

    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(ToggleLeftDock)
    }

    fn activation_priority(&self) -> u32 {
        0
    }

    fn starts_open(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    // Forward activation to both children so the outline panel begins tracking
    // the active editor (see `OutlinePanel::set_active`).
    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.project_panel
            .update(cx, |panel, cx| panel.set_active(active, window, cx));
        self.outline_panel
            .update(cx, |panel, cx| panel.set_active(active, window, cx));
    }
}

/// Status-bar button that toggles whether the reader is locked (read-only) or
/// unlocked (editing enabled).
struct LockButton {
    workspace: WeakEntity<Workspace>,
}

impl LockButton {
    fn new(workspace: WeakEntity<Workspace>) -> Self {
        Self { workspace }
    }

    fn toggle(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let unlocked = !is_unlocked(cx);
        cx.set_global(EditLock { unlocked });

        // Re-apply the new read-only state to every editor already open.
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                let editors: Vec<Entity<Editor>> = workspace
                    .items(cx)
                    .filter_map(|item| item.downcast::<Editor>())
                    .collect();
                for editor in editors {
                    editor.update(cx, |editor, _cx| editor.set_read_only(!unlocked));
                }
            });
        }

        cx.notify();
    }
}

impl Render for LockButton {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let unlocked = is_unlocked(cx);
        let (icon, tooltip) = if unlocked {
            (IconName::Pencil, "Editing enabled — click to lock")
        } else {
            (IconName::LockOutlined, "Read-only — click to enable editing")
        };

        IconButton::new("reader-edit-lock", icon)
            .icon_size(IconSize::Small)
            .tooltip(Tooltip::text(tooltip))
            .on_click(cx.listener(Self::toggle))
    }
}

impl StatusItemView for LockButton {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _cx: &App) -> Option<HideStatusItem> {
        None
    }
}

/// Status-bar item that reports language-server binary status: which servers are
/// being downloaded/checked/started, and — crucially — *why* one failed.
///
/// Language servers download and launch lazily (when the first file of a given
/// language opens), and failures otherwise only surface in the logs. This item
/// subscribes to [`LanguageRegistry::language_server_binary_statuses`] and
/// renders the most relevant state: a failure (with the full error in a tooltip)
/// takes priority over in-progress work, and when everything is idle it renders
/// nothing.
struct LspStatusItem {
    statuses: HashMap<LanguageServerName, BinaryStatus>,
    _task: Task<()>,
}

impl LspStatusItem {
    fn new(languages: Arc<LanguageRegistry>, cx: &mut Context<Self>) -> Self {
        let mut status_updates = languages.language_server_binary_statuses();
        let task = cx.spawn(async move |this, cx| {
            while let Some((name, status)) = status_updates.next().await {
                let updated = this.update(cx, |this, cx| {
                    match status {
                        // Drop servers that finished/stopped cleanly so they
                        // don't linger in the indicator.
                        BinaryStatus::None | BinaryStatus::Stopped => {
                            this.statuses.remove(&name);
                        }
                        status => {
                            this.statuses.insert(name, status);
                        }
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        });

        Self {
            statuses: HashMap::default(),
            _task: task,
        }
    }
}

impl Render for LspStatusItem {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        // Prefer reporting a failure (with its reason) over in-progress work.
        let failed: Vec<(&LanguageServerName, &String)> = self
            .statuses
            .iter()
            .filter_map(|(name, status)| match status {
                BinaryStatus::Failed { error } => Some((name, error)),
                _ => None,
            })
            .collect();

        if let Some((name, error)) = failed.first() {
            let label = if failed.len() > 1 {
                format!("{name} (+{} more) failed", failed.len() - 1)
            } else {
                format!("{name} failed")
            };
            return h_flex()
                .id("lsp-status")
                .gap_1()
                .px_1()
                .child(Icon::new(IconName::Warning).size(IconSize::Small).color(Color::Error))
                .child(Label::new(label).size(LabelSize::Small).color(Color::Error))
                .tooltip(Tooltip::text((*error).clone()))
                .into_any_element();
        }

        let working = self.statuses.iter().find_map(|(name, status)| {
            let verb = match status {
                BinaryStatus::CheckingForUpdate => "Checking",
                BinaryStatus::Downloading => "Downloading",
                BinaryStatus::Starting => "Starting",
                _ => return None,
            };
            Some(format!("{verb} {name}…"))
        });

        if let Some(label) = working {
            return h_flex()
                .id("lsp-status")
                .gap_1()
                .px_1()
                .child(Icon::new(IconName::Download).size(IconSize::Small).color(Color::Muted))
                .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                .into_any_element();
        }

        gpui::Empty.into_any_element()
    }
}

impl StatusItemView for LspStatusItem {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _cx: &App) -> Option<HideStatusItem> {
        None
    }
}
