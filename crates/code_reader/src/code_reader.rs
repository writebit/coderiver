//! A fast, read-only code reader built on top of Zed's core crates.
//!
//! This crate provides a minimal application shell that reuses Zed's project,
//! editor and language-server infrastructure to offer two headline features —
//! Go-to-Definition and Find-All-References — plus a few navigation aids
//! (fuzzy file finder, project-wide search, symbol outline, go-to-line and
//! hover documentation). Everything that is not relevant to *reading* code
//! (editing, AI, extensions, terminal, collaboration, debugging) is left out.

use std::future::Future;
use std::sync::Arc;

use editor::Editor;
use futures::future::join;
use gpui::{
    App, AsyncWindowContext, ClickEvent, Context, Entity, Global, PathPromptOptions, Render,
    WeakEntity, Window,
};
use outline_panel::OutlinePanel;
use project::DirectoryLister;
use project_panel::ProjectPanel;
use settings::{DEFAULT_KEYMAP_PATH, KeymapFile};
use ui::{IconButton, IconName, IconSize, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    AppState, HideStatusItem, ItemHandle, Open, OpenOptions, OpenVisible, Pane, StatusItemView,
    Workspace,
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

        // Add the lock toggle to the left of the status bar.
        let lock_button = cx.new(|_| LockButton::new(workspace_handle.downgrade()));
        let status_bar = workspace.status_bar().clone();
        status_bar.update(cx, |status_bar, cx| {
            status_bar.add_left_item(lock_button, window, cx);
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
                    workspace.open_panel::<ProjectPanel>(window, cx);
                }
            },
        )
        .detach();

        initialize_panels(window, cx).detach();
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

/// Loads the project panel (file tree) and outline panel into the workspace.
fn initialize_panels(
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> gpui::Task<()> {
    cx.spawn_in(window, async move |workspace_handle, cx| {
        let project_panel = ProjectPanel::load(workspace_handle.clone(), cx.clone());
        let outline_panel = OutlinePanel::load(workspace_handle.clone(), cx.clone());

        join(
            add_panel_when_ready(project_panel, workspace_handle.clone(), cx.clone()),
            add_panel_when_ready(outline_panel, workspace_handle.clone(), cx.clone()),
        )
        .await;
    })
}

async fn add_panel_when_ready<P: workspace::Panel>(
    panel_task: impl Future<Output = anyhow::Result<Entity<P>>>,
    workspace_handle: WeakEntity<Workspace>,
    mut cx: AsyncWindowContext,
) {
    if let Some(panel) = panel_task.await.log_err() {
        workspace_handle
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.add_panel(panel, window, cx);
            })
            .log_err();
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
