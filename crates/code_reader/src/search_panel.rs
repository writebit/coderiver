//! A right-dock "Search on Selection" panel.
//!
//! When enabled, selecting a single line of text in the active editor and
//! releasing the mouse copies the selection into this panel's input box and
//! runs a project-wide search for it (reusing the same `Project::search`
//! machinery that backs "Search Project"). Each match is shown as a row with
//! its file, line number and the matching line's text; clicking a row opens the
//! file and scrolls to the occurrence.
//!
//! Multiline selections are ignored — only a single-line selection triggers a
//! search.

use std::ops::Range;
use std::time::Duration;

use editor::scroll::Autoscroll;
use editor::{Editor, EditorEvent, SelectionEffects};
use gpui::{
    Context, DispatchPhase, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, MouseButton, MouseUpEvent, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, WeakEntity, Window, canvas,
    div, px,
};
use language::{OffsetRangeExt as _, Point};
use project::{Project, ProjectItem as _, ProjectPath, SearchResults, search::SearchResult};
use settings::Settings as _;
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use util::paths::PathMatcher;
use workspace::dock::{DockPosition, PanelEvent};
use workspace::{Panel, ToggleRightDock, Workspace};

use project::search::SearchQuery;

/// Debounce applied between an input change and the actual search, so that a
/// rapid sequence of edits (or selection captures) collapses into one search.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(200);

/// Upper bound on the number of matches we collect, to keep the list bounded.
const MAX_MATCHES: usize = 500;

/// Number of context lines shown above and below the occurrence line.
const CONTEXT_LINES: u32 = 2;

/// One line of context rendered under a match.
struct ContextLine {
    /// 1-based line number of this line in its buffer, shown in the gutter.
    line: u32,
    /// Raw line text (indentation preserved so the highlight column aligns).
    text: SharedString,
    /// When this is the occurrence line, the byte range of the match within
    /// `text` to highlight; `None` for the surrounding context lines.
    highlight: Option<Range<usize>>,
}

/// A single search hit, resolved to everything the row needs to render and to
/// navigate to the occurrence on click.
struct SearchMatch {
    project_path: ProjectPath,
    /// Worktree-relative path of the file, for display.
    path_label: SharedString,
    /// The occurrence line plus `CONTEXT_LINES` lines on either side.
    context: Vec<ContextLine>,
    /// The match range in buffer coordinates (== editor coordinates for the
    /// singleton-buffer editor opened from a file), used to select and scroll.
    range: Range<Point>,
}

pub struct SearchPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    /// The query input box. Selected text is written here, and typing in it
    /// searches live.
    input: Entity<Editor>,
    /// Whether selecting text auto-fills the input and searches. Manual typing
    /// always searches regardless of this flag.
    enabled: bool,
    /// Whether the panel is the visible/active panel in an open dock. The dock
    /// drives this via [`Panel::set_active`]; we only capture selections while
    /// the panel is actually showing.
    active: bool,
    /// The editor whose selection we capture on mouse-up.
    active_editor: Option<WeakEntity<Editor>>,
    matches: Vec<SearchMatch>,
    /// The query text the current `matches` correspond to, used to avoid
    /// redundantly re-running the same search (e.g. when navigating to a result
    /// re-selects the matched text).
    searched_query: Option<String>,
    focus_handle: FocusHandle,
    /// Debounce timer between an input edit and `run_search`.
    _debounce_task: Option<Task<()>>,
    /// The in-flight streaming search.
    _search_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl SearchPanel {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Select text to search…", window, cx);
            editor
        });

        let mut subscriptions = Vec::new();

        // Run a (debounced) search whenever the query input changes — whether
        // from typing or from a captured selection writing into it.
        subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, _input, event: &EditorEvent, window, cx| {
                if let EditorEvent::BufferEdited = event {
                    this.schedule_search(window, cx);
                }
            },
        ));

        // Follow the active editor so a mouse-up can read its selection.
        if let Some(workspace) = workspace.upgrade() {
            subscriptions.push(cx.subscribe_in(
                &workspace,
                window,
                |this, workspace, event, _window, cx| {
                    if let workspace::Event::ActiveItemChanged = event {
                        this.update_active_editor(workspace, cx);
                    }
                },
            ));
        }

        // Record the initially-active editor once the current workspace update
        // finishes — reading the workspace synchronously here would re-borrow it
        // while it is still being updated.
        cx.defer_in(window, |this, _window, cx| {
            if let Some(workspace) = this.workspace.upgrade() {
                this.update_active_editor(&workspace, cx);
            }
        });

        Self {
            workspace,
            project,
            input,
            enabled: true,
            active: false,
            active_editor: None,
            matches: Vec::new(),
            searched_query: None,
            focus_handle: cx.focus_handle(),
            _debounce_task: None,
            _search_task: None,
            _subscriptions: subscriptions,
        }
    }

    /// Remember the workspace's active full editor, so a mouse-up anywhere can
    /// read its current selection.
    fn update_active_editor(&mut self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        self.active_editor = workspace
            .read(cx)
            .active_item(cx)
            .and_then(|item| item.act_as::<Editor>(cx))
            .filter(|editor| editor.read(cx).mode().is_full())
            .map(|editor| editor.downgrade());
    }

    /// On mouse-up, if the panel is open and auto-capture is on, read the active
    /// editor's current selection; if it is a non-empty, single-line selection,
    /// copy it into the input box (which triggers a search).
    fn handle_mouse_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.active || !self.enabled {
            return;
        }
        let Some(editor) = self.active_editor.as_ref().and_then(|editor| editor.upgrade()) else {
            return;
        };
        self.capture_selection(&editor, window, cx);
    }

    /// A zero-size element that, on every paint, registers a window-wide
    /// left-button mouse-up listener routed to [`Self::handle_mouse_up`].
    fn mouse_up_listener(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = cx.weak_entity();
        canvas(
            |_, _, _| {},
            move |_bounds, _, window, _cx| {
                window.on_mouse_event(
                    move |event: &MouseUpEvent, phase: DispatchPhase, window, cx| {
                        if phase.bubble() && event.button == MouseButton::Left {
                            panel
                                .update(cx, |this, cx| this.handle_mouse_up(window, cx))
                                .ok();
                        }
                    },
                );
            },
        )
        .absolute()
        .size(px(0.))
    }

    /// If the editor holds a non-empty, single-line selection, copy it into the
    /// input box (which in turn triggers a search).
    fn capture_selection(
        &mut self,
        editor: &Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(text) = editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let selection = editor.selections.newest::<Point>(&snapshot);
            // Skip empty selections (a plain click) and multiline selections.
            if selection.start == selection.end || selection.start.row != selection.end.row {
                return None;
            }
            let text: String = snapshot
                .buffer_snapshot()
                .text_for_range(selection.start..selection.end)
                .collect();
            Some(text)
        }) else {
            return;
        };

        let text = text.trim();
        if text.is_empty() {
            return;
        }

        // Avoid clobbering the input (and re-searching) when the selection
        // already matches the current query — this is what happens when we
        // navigate to a result and the match becomes selected.
        if self.input.read(cx).text(cx) == text {
            return;
        }

        self.input.update(cx, |input, cx| {
            input.set_text(text, window, cx);
        });
    }

    /// Debounce, then run the search for the current input text.
    fn schedule_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._debounce_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            this.update_in(cx, |this, window, cx| this.run_search(window, cx))
                .log_err();
        }));
    }

    fn run_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query_text = self.input.read(cx).text(cx).trim().to_string();

        if query_text.is_empty() {
            self.matches.clear();
            self.searched_query = None;
            self._search_task = None;
            cx.notify();
            return;
        }

        if self.searched_query.as_deref() == Some(query_text.as_str()) {
            return;
        }
        self.searched_query = Some(query_text.clone());

        let Some(query) = SearchQuery::text(
            query_text,
            false,
            false,
            false,
            PathMatcher::default(),
            PathMatcher::default(),
            false,
            None,
        )
        .log_err() else {
            return;
        };

        let search = self
            .project
            .update(cx, |project, cx| project.search(query, cx));

        self.matches.clear();
        cx.notify();

        self._search_task = Some(cx.spawn_in(window, async move |this, cx| {
            let SearchResults { rx, _task_handle } = search;
            while let Ok(result) = rx.recv().await {
                let SearchResult::Buffer { buffer, ranges } = result else {
                    continue;
                };

                let done = this
                    .update(cx, |this, cx| {
                        let snapshot = buffer.read(cx).snapshot();
                        let Some(project_path) = buffer.read(cx).project_path(cx) else {
                            return false;
                        };
                        let path_label: SharedString =
                            project_path.path.as_unix_str().to_string().into();

                        let max_row = snapshot.max_point().row;
                        for range in &ranges {
                            if this.matches.len() >= MAX_MATCHES {
                                return true;
                            }
                            let point_range = range.to_point(&snapshot);
                            let row = point_range.start.row;

                            let first_row = row.saturating_sub(CONTEXT_LINES);
                            let last_row = (row + CONTEXT_LINES).min(max_row);
                            let mut context: Vec<ContextLine> = (first_row..=last_row)
                                .map(|r| {
                                    let text: String = snapshot
                                        .text_for_range(
                                            Point::new(r, 0)..Point::new(r, snapshot.line_len(r)),
                                        )
                                        .collect();
                                    // Only the occurrence line carries a
                                    // highlight; columns are byte offsets.
                                    let highlight = (r == row).then(|| {
                                        let start = point_range.start.column as usize;
                                        let end = if point_range.end.row == row {
                                            point_range.end.column as usize
                                        } else {
                                            text.len()
                                        };
                                        start..end.min(text.len())
                                    });
                                    ContextLine {
                                        line: r + 1,
                                        text: text.into(),
                                        highlight,
                                    }
                                })
                                .collect();

                            // Only trim blank lines that form a contiguous run
                            // at the outer edges (above the first content line
                            // or below the last). Blank lines sandwiched between
                            // content and the occurrence are kept, and the
                            // occurrence line itself is never trimmed.
                            let occurrence = (row - first_row) as usize;
                            while context.len() > occurrence + 1
                                && context.last().is_some_and(|l| l.text.trim().is_empty())
                            {
                                context.pop();
                            }
                            let leading = context
                                .iter()
                                .take(occurrence)
                                .take_while(|l| l.text.trim().is_empty())
                                .count();
                            context.drain(..leading);

                            // Strip the indentation common to every shown line so
                            // results hug the left edge, while preserving the
                            // relative indent between the lines. Leading whitespace
                            // is ASCII (spaces/tabs), so the byte count is a valid
                            // slice boundary on each line.
                            let common_indent = context
                                .iter()
                                .map(|line| line.text.len() - line.text.trim_start().len())
                                .min()
                                .unwrap_or(0);
                            if common_indent > 0 {
                                for line in &mut context {
                                    line.text = line.text[common_indent..].to_string().into();
                                    if let Some(highlight) = &mut line.highlight {
                                        highlight.start = highlight.start.saturating_sub(common_indent);
                                        highlight.end = highlight.end.saturating_sub(common_indent);
                                    }
                                }
                            }

                            this.matches.push(SearchMatch {
                                project_path: project_path.clone(),
                                path_label: path_label.clone(),
                                context,
                                range: point_range,
                            });
                        }
                        false
                    })
                    .unwrap_or(true);

                this.update(cx, |_this, cx| cx.notify()).log_err();
                if done {
                    break;
                }
            }
            drop(_task_handle);
        }));
    }

    /// Open the file for the match at `ix` and scroll to the occurrence.
    fn open_match(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(search_match) = self.matches.get(ix) else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project_path = search_match.project_path.clone();
        let range = search_match.range.clone();

        let open_task = workspace.update(cx, |workspace, cx| {
            workspace.open_path(project_path, None, true, window, cx)
        });

        cx.spawn_in(window, async move |_this, cx| {
            let Some(item) = open_task.await.log_err() else {
                return;
            };
            let Some(editor) = item.downcast::<Editor>() else {
                return;
            };
            editor
                .update_in(cx, |editor, window, cx| {
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()),
                        window,
                        cx,
                        |s| s.select_ranges([range.start..range.end]),
                    );
                })
                .log_err();
        })
        .detach();
    }

    fn toggle_enabled(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.enabled = !self.enabled;
        cx.notify();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.enabled;
        h_flex()
            .p_2()
            .gap_2()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(Label::new("Search on Selection").size(LabelSize::Small))
            .child(
                Button::new("toggle-search-on-select", if enabled { "On" } else { "Off" })
                    .label_size(LabelSize::Small)
                    .toggle_state(enabled)
                    .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                    .tooltip(Tooltip::text(if enabled {
                        "Selecting text auto-searches — click to disable"
                    } else {
                        "Auto-search on selection is off — click to enable"
                    }))
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_enabled(window, cx))),
            )
    }

    fn render_results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();

        if self.matches.is_empty() {
            let message = if self.searched_query.is_some() {
                "No results"
            } else {
                "Select a word in the editor to search the project."
            };
            return div()
                .p_3()
                .child(Label::new(message).size(LabelSize::Small).color(Color::Muted))
                .into_any_element();
        }

        // Render both the path line and the code lines in the editor's font size.
        let buffer_font = theme_settings::ThemeSettings::get_global(cx).buffer_font.clone();
        let buffer_font_size = theme_settings::ThemeSettings::get_global(cx).buffer_font_size(cx);
        // Light yellow background with dark text for the matched substring, so it
        // stays legible in both light and dark themes.
        let highlight_bg = gpui::rgb(0xFFF59D);
        let highlight_fg = gpui::rgb(0x1A1A1A);

        let rows = self.matches.iter().enumerate().map(|(ix, search_match)| {
            // Size the gutter to the widest line number in this match's context
            // so the numbers stay right-aligned and the code starts at a
            // consistent column.
            let gutter_chars = search_match
                .context
                .iter()
                .map(|line| line.line)
                .max()
                .unwrap_or(0)
                .max(1)
                .ilog10() as usize
                + 1;

            let code_line = |line: &ContextLine| {
                let gutter = div()
                    .flex_none()
                    .pr_2()
                    .text_color(colors.text_muted)
                    .child(format!("{:>width$}", line.line, width = gutter_chars));

                let code = h_flex()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(buffer_font_size);
                let code = match line.highlight.clone().filter(|hl| hl.end <= line.text.len()) {
                    Some(hl) => code
                        .text_color(colors.text)
                        .child(SharedString::from(line.text[..hl.start].to_string()))
                        .child(
                            div()
                                .flex_none()
                                .bg(highlight_bg)
                                .text_color(highlight_fg)
                                .child(SharedString::from(line.text[hl.clone()].to_string())),
                        )
                        .child(SharedString::from(line.text[hl.end..].to_string())),
                    None => code.text_ellipsis().text_color(colors.text).child(
                        // Keep blank lines occupying a row.
                        if line.text.is_empty() {
                            SharedString::from(" ")
                        } else {
                            line.text.clone()
                        },
                    ),
                };

                h_flex()
                    .w_full()
                    .font_family(buffer_font.family.clone())
                    .font_features(buffer_font.features.clone())
                    .text_size(buffer_font_size)
                    .child(gutter)
                    .child(code)
            };

            div()
                .id(("search-result", ix))
                .px_2()
                .py_1()
                .cursor_pointer()
                .hover(|style| style.bg(colors.element_hover))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_match(ix, window, cx)
                }))
                .child(
                    h_flex()
                        .gap_1()
                        .text_size(buffer_font_size)
                        // File path stands out in the accent color.
                        .child(
                            div()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_color(colors.text_accent)
                                .child(search_match.path_label.clone()),
                        ),
                )
                .child(v_flex().children(search_match.context.iter().map(code_line)))
        });

        v_flex()
            .id("search-results")
            .size_full()
            .overflow_y_scroll()
            .children(rows)
            .into_any_element()
    }
}

impl Focusable for SearchPanel {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for SearchPanel {}

impl Render for SearchPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("SearchPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            // A zero-size canvas whose only job is to register a window-wide
            // mouse-up listener each frame. The window repaints continuously
            // while the user drags a selection in the editor, so this listener
            // is armed at the moment the drag ends on mouse-up.
            .child(self.mouse_up_listener(cx))
            .child(self.render_header(cx))
            .child(
                div()
                    .p_2()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(self.input.clone()),
            )
            .child(self.render_results(cx))
    }
}

impl Panel for SearchPanel {
    fn persistent_name() -> &'static str {
        "SearchPanel"
    }

    fn panel_key() -> &'static str {
        "SearchPanel"
    }

    fn position(&self, _window: &Window, _cx: &gpui::App) -> DockPosition {
        DockPosition::Right
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Right
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

    fn default_size(&self, _window: &Window, _cx: &gpui::App) -> Pixels {
        px(360.)
    }

    fn icon(&self, _window: &Window, _cx: &gpui::App) -> Option<IconName> {
        Some(IconName::MagnifyingGlass)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &gpui::App) -> Option<&'static str> {
        Some("Search on Selection")
    }

    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(ToggleRightDock)
    }

    fn activation_priority(&self) -> u32 {
        1
    }

    fn starts_open(&self, _window: &Window, _cx: &gpui::App) -> bool {
        true
    }

    fn set_active(&mut self, active: bool, _window: &mut Window, _cx: &mut Context<Self>) {
        self.active = active;
    }
}
