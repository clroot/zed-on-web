//! Chooses the project to open by browsing the directories of the server.

use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    KeyBinding, Subscription, Task, WeakEntity, Window, actions, prelude::*,
};
use picker::{Picker, PickerDelegate};
use ui::{ListItem, ListItemSpacing, ListSubHeader, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::{
    application_state::is_apple_platform,
    projects::{
        self, DirectoryEntry, DirectoryListing, PathQuery, breadcrumbs, matching_indices,
        project_name, with_trailing_separator,
    },
};

actions!(
    zed_web,
    [
        /// Opens a directory of the server as a project.
        OpenProject,
        /// Opens the directory that is selected in the project picker in a new browser tab.
        OpenSelectedInNewTab
    ]
);

pub fn bind_keys(cx: &mut App) {
    let mut keystrokes = ["cmd-shift-enter", "ctrl-shift-enter"];
    // The picker shows the last one.
    if is_apple_platform() {
        keystrokes.reverse();
    }
    cx.bind_keys(keystrokes.map(|keystrokes| {
        KeyBinding::new(
            keystrokes,
            OpenSelectedInNewTab,
            Some("ProjectPicker > Picker > Editor"),
        )
    }));
}

pub struct ProjectPicker {
    picker: Entity<Picker<ProjectPickerDelegate>>,
    _subscription: Subscription,
}

impl ProjectPicker {
    pub fn toggle(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        let weak_workspace = workspace.weak_handle();
        workspace.toggle_modal(window, cx, |window, cx| {
            Self::new(weak_workspace, window, cx)
        });
    }

    fn new(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let delegate = ProjectPickerDelegate {
            workspace,
            recent_projects: projects::recent_projects(cx),
            start_directory: None,
            listing: None,
            error: None,
            is_loading: true,
            shows_hidden: false,
            rows: Vec::new(),
            selected_index: 0,
        };
        let picker = cx.new(|cx| {
            Picker::list(delegate, window, cx)
                .initial_width(rems(42.))
                .show_scrollbar(true)
                // Its contents would be outdated.
                .reopenable(false, cx)
        });
        Self {
            _subscription: cx
                .subscribe(&picker, |_, _, _: &DismissEvent, cx| cx.emit(DismissEvent)),
            picker,
        }
    }

    fn open_selected_in_new_tab(
        &mut self,
        _: &OpenSelectedInNewTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picker.update(cx, |picker, cx| {
            picker.delegate.open_selected(Target::NewTab, window, cx)
        });
    }
}

impl ModalView for ProjectPicker {}

impl EventEmitter<DismissEvent> for ProjectPicker {}

impl Focusable for ProjectPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for ProjectPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("ProjectPicker")
            .on_action(cx.listener(Self::open_selected_in_new_tab))
            .child(self.picker.clone())
    }
}

#[derive(Clone, Copy)]
enum Target {
    ThisTab,
    NewTab,
}

enum Row {
    Heading(&'static str),
    RecentProject(String),
    /// The directory whose contents are listed.
    ThisDirectory(String),
    Parent(String),
    Directory(DirectoryEntry),
}

impl Row {
    /// What opening the row opens.
    fn project_path(&self) -> Option<&str> {
        match self {
            Self::Heading(_) | Self::Parent(_) => None,
            Self::RecentProject(path) | Self::ThisDirectory(path) => Some(path),
            Self::Directory(entry) => Some(&entry.path),
        }
    }
}

struct LoadedListing {
    /// What was asked for, which may contain links and `~`.
    directory: Option<String>,
    includes_hidden: bool,
    listing: DirectoryListing,
}

pub struct ProjectPickerDelegate {
    workspace: WeakEntity<Workspace>,
    recent_projects: Vec<String>,
    start_directory: Option<String>,
    listing: Option<LoadedListing>,
    error: Option<SharedString>,
    is_loading: bool,
    shows_hidden: bool,
    rows: Vec<Row>,
    selected_index: usize,
}

impl ProjectPickerDelegate {
    fn update_rows(&mut self, query: &PathQuery) {
        self.rows.clear();
        let is_start = query.directory.is_none();
        if is_start {
            let mut matches = matching_indices(
                self.recent_projects.iter().map(String::as_str),
                &query.filter,
            );
            // Unlike for directories, the order says something.
            matches.sort();
            if !matches.is_empty() {
                self.rows.push(Row::Heading("Recent Projects"));
            }
            self.rows.extend(
                matches
                    .into_iter()
                    .filter_map(|index| self.recent_projects.get(index).cloned())
                    .map(Row::RecentProject),
            );
        }
        let has_recent_projects = !self.rows.is_empty();

        let mut first_directory_index = None;
        if let Some(LoadedListing { listing, .. }) = &self.listing {
            let matches = matching_indices(
                listing.entries.iter().map(|entry| entry.name.as_str()),
                &query.filter,
            );
            let is_filtered = !query.filter.is_empty();
            if !is_filtered || !matches.is_empty() {
                self.rows.push(Row::Heading("Folders"));
            }
            if !is_filtered {
                self.rows.push(Row::ThisDirectory(listing.path.clone()));
                self.rows.extend(listing.parent.clone().map(Row::Parent));
            }
            if !matches.is_empty() {
                first_directory_index = Some(self.rows.len());
            }
            self.rows.extend(
                matches
                    .into_iter()
                    .filter_map(|index| listing.entries.get(index).cloned())
                    .map(Row::Directory),
            );
        }

        // Opening the directory that browsing starts in, such as the home directory, is rarely
        // what anyone wants, so it has to be selected on purpose.
        self.selected_index = first_directory_index
            .filter(|_| is_start && !has_recent_projects)
            .or_else(|| {
                self.rows
                    .iter()
                    .position(|row| !matches!(row, Row::Heading(_)))
            })
            .unwrap_or(0);
    }

    fn open_selected(&self, target: Target, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(path) = self
            .rows
            .get(self.selected_index)
            .and_then(Row::project_path)
        {
            self.open(path.to_string(), target, window, cx);
        }
    }

    fn open(
        &self,
        path: String,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        let workspace = self.workspace.clone();
        match target {
            Target::NewTab => {
                if let Err(error) = projects::open_in_new_tab(&path) {
                    show_error(&workspace, error, cx);
                }
            }
            Target::ThisTab => {
                window
                    .spawn(cx, async move |cx| {
                        if let Err(error) = projects::open_in_this_tab(&path, &workspace, cx).await
                        {
                            cx.update(|_, cx| show_error(&workspace, error, cx))
                                .log_err();
                        }
                    })
                    .detach();
            }
        }
        cx.emit(DismissEvent);
    }

    fn render_breadcrumbs(
        &self,
        listing: &DirectoryListing,
        cx: &mut Context<Picker<Self>>,
    ) -> impl IntoElement {
        let mut elements = Vec::new();
        for (index, (name, path)) in breadcrumbs(&listing.path, listing.root_dir.as_deref())
            .into_iter()
            .enumerate()
        {
            if index > 1 || (index == 1 && listing.root_dir.is_some()) {
                elements.push(Label::new("/").color(Color::Muted).into_any_element());
            }
            elements.push(
                Button::new(("breadcrumb", index), name)
                    .label_size(LabelSize::Small)
                    .color(Color::Muted)
                    .on_click(cx.listener(move |picker, _, window, cx| {
                        cx.stop_propagation();
                        picker.set_query(&with_trailing_separator(&path), window, cx);
                    }))
                    .into_any_element(),
            );
        }
        h_flex().flex_wrap().px_2().pt_1().children(elements)
    }

    fn render_open_buttons(
        &self,
        index: usize,
        path: &str,
        cx: &mut Context<Picker<Self>>,
    ) -> impl IntoElement {
        let open = |target: Target| {
            let path = path.to_string();
            cx.listener(
                move |picker: &mut Picker<Self>, _: &gpui::ClickEvent, window, cx| {
                    // The row would otherwise browse the directory as well.
                    cx.stop_propagation();
                    picker.delegate.open(path.clone(), target, window, cx);
                },
            )
        };
        h_flex()
            .gap_1()
            .child(
                Button::new(("open", index), "Open")
                    .label_size(LabelSize::Small)
                    .on_click(open(Target::ThisTab)),
            )
            .child(
                IconButton::new(("open-in-new-tab", index), IconName::ArrowUpRight)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text("Open in New Tab"))
                    .on_click(open(Target::NewTab)),
            )
    }
}

fn show_error(workspace: &WeakEntity<Workspace>, error: anyhow::Error, cx: &mut App) {
    log::error!("could not open the project: {error:#}");
    workspace
        .update(cx, |workspace, cx| {
            workspace.show_error(format!("Could not open the project: {error:#}"), cx)
        })
        .log_err();
}

impl PickerDelegate for ProjectPickerDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "remote project picker"
    }

    fn match_count(&self) -> usize {
        self.rows.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = index;
    }

    fn can_select(&self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) -> bool {
        self.rows
            .get(index)
            .is_some_and(|row| !matches!(row, Row::Heading(_)))
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Search projects, or type a path such as ~/projects…".into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        self.error.clone().or_else(|| {
            Some(if self.is_loading {
                "Loading…".into()
            } else {
                "No matching folders".into()
            })
        })
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = PathQuery::parse(&query, self.start_directory.as_deref());
        let include_hidden = self.shows_hidden || query.filter.starts_with('.');
        if self.listing.as_ref().is_some_and(|loaded| {
            loaded.directory == query.directory && loaded.includes_hidden == include_hidden
        }) {
            self.error = None;
            self.is_loading = false;
            self.update_rows(&query);
            return Task::ready(());
        }
        self.is_loading = true;
        if self.listing.is_none() {
            // Recent projects can be opened before the server has answered.
            self.update_rows(&query);
        }
        cx.spawn(async move |picker, cx| {
            let result = projects::list_directory(query.directory.as_deref(), include_hidden).await;
            picker
                .update(cx, |picker, _| {
                    let this = &mut picker.delegate;
                    this.is_loading = false;
                    match result {
                        Ok(listing) => {
                            if query.directory.is_none() {
                                this.start_directory = Some(listing.path.clone());
                            }
                            this.error = None;
                            this.listing = Some(LoadedListing {
                                directory: query.directory.clone(),
                                includes_hidden: include_hidden,
                                listing,
                            });
                        }
                        Err(error) => {
                            this.error = Some(format!("{error:#}").into());
                            this.listing = None;
                        }
                    }
                    this.update_rows(&query);
                })
                .log_err();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let directory = match self.rows.get(self.selected_index) {
            Some(Row::Parent(path)) => path,
            Some(Row::Directory(entry)) if !secondary => &entry.path,
            _ => return self.open_selected(Target::ThisTab, window, cx),
        };
        let query = with_trailing_separator(directory);
        cx.defer_in(window, move |picker, window, cx| {
            picker.set_query(&query, window, cx)
        });
    }

    fn confirm_completion(
        &mut self,
        _: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<String> {
        match self.rows.get(self.selected_index)? {
            Row::Heading(_) => None,
            Row::Parent(path) | Row::RecentProject(path) | Row::ThisDirectory(path) => {
                Some(with_trailing_separator(path))
            }
            Row::Directory(entry) => Some(with_trailing_separator(&entry.path)),
        }
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let row = self.rows.get(index)?;
        let (icon, name, detail) = match row {
            Row::Heading(heading) => {
                return Some(ListSubHeader::new(*heading).inset(true).into_any_element());
            }
            Row::RecentProject(path) => (
                IconName::HistoryRerun,
                project_name(path).to_string(),
                Some(path.clone()),
            ),
            Row::ThisDirectory(path) => (
                IconName::FolderOpen,
                "Open This Folder".to_string(),
                Some(path.clone()),
            ),
            Row::Parent(_) => (IconName::ArrowUp, ".. (Parent)".to_string(), None),
            Row::Directory(entry) => (IconName::Folder, entry.name.clone(), None),
        };
        let is_git_repository = matches!(row, Row::Directory(entry) if entry.is_git_repo);
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                .child(
                    h_flex()
                        .gap_2()
                        .min_w_0()
                        .child(Label::new(name).single_line())
                        .when(is_git_repository, |this| {
                            this.child(
                                h_flex()
                                    .gap_0p5()
                                    .child(
                                        Icon::new(IconName::GitBranch)
                                            .size(IconSize::XSmall)
                                            .color(Color::Accent),
                                    )
                                    .child(
                                        Label::new("Git")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Accent),
                                    ),
                            )
                        })
                        .children(detail.map(|detail| {
                            Label::new(detail)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate_start()
                        })),
                )
                .end_slot::<AnyElement>(
                    row.project_path()
                        .map(|path| self.render_open_buttons(index, path, cx).into_any_element()),
                )
                .into_any_element(),
        )
    }

    fn render_header(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        let loaded = self.listing.as_ref()?;
        Some(
            self.render_breadcrumbs(&loaded.listing, cx)
                .into_any_element(),
        )
    }

    fn render_footer(
        &self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let can_open = self
            .rows
            .get(self.selected_index)
            .is_some_and(|row| row.project_path().is_some());
        let focus_handle = window.focused(cx);
        let key_binding = |action: &dyn gpui::Action, cx: &App| {
            focus_handle
                .as_ref()
                .map(|focus_handle| ui::KeyBinding::for_action_in(action, focus_handle, cx))
        };
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .gap_1()
                .justify_between()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Button::new("show-hidden", "Show Hidden Folders")
                        .label_size(LabelSize::Small)
                        .start_icon(
                            Icon::new(if self.shows_hidden {
                                IconName::Eye
                            } else {
                                IconName::EyeOff
                            })
                            .size(IconSize::Small)
                            .color(Color::Muted),
                        )
                        .toggle_state(self.shows_hidden)
                        .on_click(cx.listener(|picker, _, window, cx| {
                            picker.delegate.shows_hidden = !picker.delegate.shows_hidden;
                            picker.refresh(window, cx);
                        })),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            Button::new("open-selected-in-new-tab", "Open in New Tab")
                                .label_size(LabelSize::Small)
                                .disabled(!can_open)
                                .key_binding(key_binding(&OpenSelectedInNewTab, cx))
                                .on_click(cx.listener(|picker, _, window, cx| {
                                    picker.delegate.open_selected(Target::NewTab, window, cx)
                                })),
                        )
                        .child(
                            Button::new("open-selected", "Open")
                                .label_size(LabelSize::Small)
                                .disabled(!can_open)
                                .key_binding(key_binding(&menu::SecondaryConfirm, cx))
                                .on_click(cx.listener(|picker, _, window, cx| {
                                    picker.delegate.open_selected(Target::ThisTab, window, cx)
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}
