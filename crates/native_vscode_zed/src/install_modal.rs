//! "VS Code: Install Extension": search Open VSX, pick a result, install it.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, ParentElement,
    Render, SharedString, Task, WeakEntity, Window,
};
use native_osscode_registry::{ExtensionSummary, OpenVsx, SearchQuery};
use picker::{Picker, PickerDelegate};
use ui::{ListItem, ListItemSpacing, prelude::*};
use workspace::ModalView;

use crate::{VsCodeExtensions, install_extension};

/// Typing pauses this long before the registry is asked.
const SEARCH_DELAY: Duration = Duration::from_millis(250);
/// Shorter queries are too vague to be worth a request.
const MIN_QUERY_CHARACTERS: usize = 2;
/// Results per search.
const RESULTS: u32 = 30;

pub struct InstallExtensionModal {
    pub(crate) picker: Entity<Picker<InstallDelegate>>,
}

impl InstallExtensionModal {
    pub fn new(
        extensions: Entity<VsCodeExtensions>,
        registry: Arc<OpenVsx>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let installed = extensions.read(cx).installed_keys();
        let delegate = InstallDelegate {
            modal: cx.entity().downgrade(),
            extensions,
            registry,
            installed,
            results: Vec::new(),
            selected_index: 0,
            status: Status::Idle,
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        Self { picker }
    }
}

impl Render for InstallExtensionModal {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("VsCodeInstallExtension")
            .child(self.picker.clone())
    }
}

impl Focusable for InstallExtensionModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for InstallExtensionModal {}
impl ModalView for InstallExtensionModal {}

enum Status {
    Idle,
    Searching,
    Failed(String),
    Done,
}

pub struct InstallDelegate {
    modal: WeakEntity<InstallExtensionModal>,
    extensions: Entity<VsCodeExtensions>,
    registry: Arc<OpenVsx>,
    /// Lower-cased `publisher.name` of what is installed.
    installed: HashSet<String>,
    pub(crate) results: Vec<ExtensionSummary>,
    selected_index: usize,
    status: Status,
}

impl PickerDelegate for InstallDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "install VS Code extension"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Search Open VSX (a name, a publisher, a keyword)…".into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some(match &self.status {
            Status::Idle => "Type at least two characters to search Open VSX".into(),
            Status::Searching => "Searching…".into(),
            Status::Failed(reason) => format!("Search failed: {reason}").into(),
            Status::Done => "No extension matches".into(),
        })
    }

    fn match_count(&self) -> usize {
        self.results.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        index: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let text = query.trim().to_string();
        if text.chars().count() < MIN_QUERY_CHARACTERS {
            self.results.clear();
            self.status = Status::Idle;
            cx.notify();
            return Task::ready(());
        }
        self.status = Status::Searching;
        let registry = self.registry.clone();
        cx.spawn_in(window, async move |this, cx| {
            // A newer query drops this task: only a pause in typing reaches
            // the network.
            cx.background_executor().timer(SEARCH_DELAY).await;
            let found = cx
                .background_spawn(async move {
                    let mut search = SearchQuery::new(text);
                    search.size = RESULTS;
                    registry.search(&search)
                })
                .await;
            this.update(cx, |this, cx| {
                match found {
                    Ok(page) => {
                        this.delegate.results = page.results;
                        this.delegate.status = Status::Done;
                    }
                    Err(error) => {
                        this.delegate.results.clear();
                        this.delegate.status = Status::Failed(error.to_string());
                    }
                }
                this.delegate.selected_index = 0;
                cx.notify();
            })
            .ok();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(chosen) = self.results.get(self.selected_index) {
            install_extension(
                self.extensions.clone(),
                self.registry.clone(),
                chosen.extension.clone(),
                cx,
            );
        }
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let found = self.results.get(index)?;
        let title = found
            .display_name
            .clone()
            .unwrap_or_else(|| found.extension.to_string());
        let installed = self.installed.contains(&found.extension.key());
        let summary = format!(
            "{} · {} · v{}{}",
            found.extension,
            downloads(found.download_count),
            found.version,
            if found.pre_release {
                " · pre-release"
            } else {
                ""
            },
        );
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    v_flex()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(Label::new(title))
                                .when(found.verified, |row| {
                                    row.child(
                                        Label::new("verified")
                                            .color(Color::Success)
                                            .size(LabelSize::Small),
                                    )
                                })
                                .when(found.deprecated, |row| {
                                    row.child(
                                        Label::new("deprecated")
                                            .color(Color::Warning)
                                            .size(LabelSize::Small),
                                    )
                                })
                                .when(installed, |row| {
                                    row.child(
                                        Label::new("installed")
                                            .color(Color::Accent)
                                            .size(LabelSize::Small),
                                    )
                                }),
                        )
                        .child(
                            Label::new(summary)
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        )
                        .when_some(found.description.clone(), |column, description| {
                            column.child(
                                Label::new(description)
                                    .color(Color::Muted)
                                    .size(LabelSize::Small)
                                    .truncate(),
                            )
                        }),
                ),
        )
    }
}

fn downloads(count: u64) -> String {
    match count {
        0..=999 => format!("{count} downloads"),
        1_000..=999_999 => format!("{:.1}k downloads", count as f64 / 1_000.0),
        _ => format!("{:.1}M downloads", count as f64 / 1_000_000.0),
    }
}

#[cfg(test)]
mod tests {
    use super::downloads;

    #[test]
    fn download_counts_are_short() {
        assert_eq!(downloads(0), "0 downloads");
        assert_eq!(downloads(999), "999 downloads");
        assert_eq!(downloads(1_500), "1.5k downloads");
        assert_eq!(downloads(9_337_378), "9.3M downloads");
    }
}
