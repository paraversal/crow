//! Open With ▸ Other… and the palette's Open With…: a palette-style sheet that lists the
//! apps suggested for the selection, then every installed app, filtered as you type.
//! Return opens the files in the app under the cursor; Esc closes without opening.

use std::path::PathBuf;

use crow_macos::OpenWithApp;
use crow_search::FuzzyMatcher;
use gpui::{
    Context, Entity, FontWeight, IntoElement, Role, ScrollStrategy, Subscription, UniformListScrollHandle, Window, div,
    img, px, uniform_list,
};

use super::*;
use crate::chrome::{self, SheetWidth};
use crate::text_input::{TextInput, TextInputEvent};

const ROW: f32 = 36.;
const MAX_LIST: f32 = 396.;

/// Which part of the list a row is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Section {
    Suggested,
    All,
}

/// One row of the chooser: a section title, or an app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ChooserRow {
    Header(Section),
    App { app: OpenWithApp, default: bool },
}

/// The rows for `query`: the suggested apps (the default first while the query is empty),
/// then every other installed app, each part ordered by name or, once something is typed,
/// by how well it matches. A part with no apps has no title.
pub(super) fn chooser_rows(
    query: &str,
    suggested: &[OpenWithApp],
    has_default: bool,
    installed: &[OpenWithApp],
) -> Vec<ChooserRow> {
    let mut fuzzy = (!query.is_empty()).then(|| FuzzyMatcher::new(query));
    let mut pick = |apps: Vec<(usize, &OpenWithApp)>| -> Vec<(usize, OpenWithApp)> {
        match &mut fuzzy {
            None => apps.into_iter().map(|(at, app)| (at, app.clone())).collect(),
            Some(fuzzy) => {
                let mut scored: Vec<(u32, usize, &OpenWithApp)> =
                    apps.into_iter().filter_map(|(at, app)| fuzzy.score(&app.name).map(|s| (s, at, app))).collect();
                scored.sort_by_key(|(score, at, _)| (std::cmp::Reverse(*score), *at));
                scored.into_iter().map(|(_, at, app)| (at, app.clone())).collect()
            }
        }
    };
    let suggested_paths: std::collections::HashSet<&PathBuf> = suggested.iter().map(|app| &app.path).collect();
    let first = pick(suggested.iter().enumerate().collect());
    let mut others: Vec<&OpenWithApp> = installed.iter().filter(|app| !suggested_paths.contains(&app.path)).collect();
    others.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.path.cmp(&b.path)));
    let rest = pick(others.into_iter().enumerate().collect());
    let mut rows = Vec::with_capacity(first.len() + rest.len() + 2);
    if !first.is_empty() {
        rows.push(ChooserRow::Header(Section::Suggested));
        rows.extend(first.into_iter().map(|(at, app)| ChooserRow::App { app, default: has_default && at == 0 }));
    }
    if !rest.is_empty() {
        rows.push(ChooserRow::Header(Section::All));
        rows.extend(rest.into_iter().map(|(_, app)| ChooserRow::App { app, default: false }));
    }
    rows
}

pub(super) struct AppChooser {
    pub(super) input: Entity<TextInput>,
    /// The files the chosen app opens.
    targets: Vec<PathBuf>,
    suggested: Vec<OpenWithApp>,
    has_default: bool,
    /// Every installed app; `None` while the Applications folders are read.
    installed: Option<Vec<OpenWithApp>>,
    rows: Vec<ChooserRow>,
    /// An index into `rows`, always on an app while there is one.
    cursor: usize,
    scroll: UniformListScrollHandle,
    _subscription: Subscription,
}

impl CrowWindow {
    /// Open the chooser for `targets`, the suggested apps listed first.
    pub(super) fn open_app_chooser(
        &mut self,
        targets: Vec<PathBuf>,
        suggested: crow_macos::OpenWithApps,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() || targets.is_empty() {
            return;
        }
        let input =
            cx.new(|cx| TextInput::new(String::new(), "Choose an app", cx).bare().with_aria_label("Open with app"));
        let subscription = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            TextInputEvent::Changed => this.refresh_app_chooser(cx),
            TextInputEvent::Confirmed => this.confirm_app_chooser(window, cx),
            TextInputEvent::Cancelled => this.close_app_chooser(window, cx),
            TextInputEvent::BackspaceAtStart | TextInputEvent::CompletionRequested => {}
        });
        window.focus(&input.read(cx).focus_handle(cx), cx);
        self.app_chooser = Some(AppChooser {
            input,
            targets,
            has_default: suggested.has_default,
            suggested: suggested.apps,
            installed: None,
            rows: Vec::new(),
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
            _subscription: subscription,
        });
        self.refresh_app_chooser(cx);
        let effects = crate::effects::effects(cx);
        let listing = cx.background_spawn(async move { effects.installed_apps() });
        cx.spawn(async move |this, cx| {
            let installed = listing.await;
            this.update(cx, |this, cx| {
                if let Some(chooser) = &mut this.app_chooser {
                    chooser.installed = Some(installed);
                    this.refresh_app_chooser(cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn refresh_app_chooser(&mut self, cx: &mut Context<Self>) {
        let Some(chooser) = &mut self.app_chooser else { return };
        let query = chooser.input.read(cx).text().to_owned();
        let installed = chooser.installed.as_deref().unwrap_or_default();
        chooser.rows = chooser_rows(&query, &chooser.suggested, chooser.has_default, installed);
        chooser.cursor = first_app(&chooser.rows, 0, 1).unwrap_or(0);
        chooser.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn move_app_chooser(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(chooser) = &mut self.app_chooser else { return };
        let step = if delta < 0 { -1 } else { 1 };
        let from = chooser.cursor as isize + step;
        if from < 0 {
            return;
        }
        if let Some(next) = first_app(&chooser.rows, from as usize, step) {
            chooser.cursor = next;
            // Up to the first app shows its section title too.
            let shown = if first_app(&chooser.rows, 0, 1) == Some(next) { 0 } else { next };
            chooser.scroll.scroll_to_item(shown, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn close_app_chooser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !retire!(self, cx, app_chooser) {
            return;
        }
        self.focus_center(window, cx);
        cx.notify();
    }

    /// Open the files in the app under the cursor, then close.
    fn confirm_app_chooser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(chooser) = &self.app_chooser else { return };
        let Some(ChooserRow::App { app, .. }) = chooser.rows.get(chooser.cursor) else {
            crate::feedback::refuse(crate::feedback::RefuseTarget::Field(&chooser.input.clone()), window, cx);
            return;
        };
        let (targets, app) = (chooser.targets.clone(), app.path.clone());
        self.close_app_chooser(window, cx);
        open_with(targets, app, cx);
    }

    pub(super) fn render_app_chooser(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let chooser = self.app_chooser.as_ref()?;
        let ui = cx.global::<Ui>();
        let theme = ui.theme.clone();
        let vim = ui.settings.keymap == crow_core::KeymapLayer::Vim;
        let muted = color(theme.role("fg-muted"));
        let border = color(theme.role("border"));
        let count = chooser.rows.len();
        let height = (count.max(1) as f32 * ROW + 12.).min(MAX_LIST);
        let width = (f32::from(window.viewport_size().width) - 32.).min(520.);
        let what = match chooser.targets.as_slice() {
            [one] => format!("Open “{}” with", crate::style::display_name(one)),
            many => format!("Open {} items with", many.len()),
        };
        let input_row = div()
            .h(px(50.))
            .px(px(16.))
            .flex()
            .items_center()
            .gap(px(12.))
            .border_b_1()
            .border_color(border)
            .child(div().flex_none().text_size(px(12.)).text_color(muted).child(what))
            .child(div().flex_1().min_w_0().text_size(px(15.)).child(chooser.input.clone()));
        let rows = chooser.rows.clone();
        let cursor = chooser.cursor;
        let theme_rows = theme.clone();
        let list: gpui::AnyElement = if rows.is_empty() {
            div()
                .h(px(ROW + 12.))
                .px(px(16.))
                .flex()
                .items_center()
                .text_size(px(13.))
                .text_color(muted)
                .child(if chooser.installed.is_none() { "Listing apps…" } else { "No apps" })
                .into_any_element()
        } else {
            div()
                .id("app-chooser-list")
                .role(Role::ListBox)
                .aria_label("Apps")
                .h(px(height))
                .p(px(6.))
                .child(
                    uniform_list(
                        "app-chooser-rows",
                        rows.len(),
                        cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                            range.map(|i| app_chooser_row(&rows, i, i == cursor, &theme_rows, cx)).collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&chooser.scroll)
                    .size_full(),
                )
                .into_any_element()
        };
        let mut context = "Sheet Palette".to_owned();
        if vim {
            context.push_str(" vim");
        }
        Some(chrome::sheet(
            chrome::sheet_panel("app-chooser", SheetWidth::Wide, &theme)
                .mt(px(14.))
                .w(px(width))
                .aria_label("Open With")
                .key_context(context.as_str())
                .on_action(cx.listener(|this, _: &MoveUp, _, cx| this.move_app_chooser(-1, cx)))
                .on_action(cx.listener(|this, _: &MoveDown, _, cx| this.move_app_chooser(1, cx)))
                .flex()
                .flex_col()
                .child(input_row)
                .child(list),
            &theme,
            cx.global::<Ui>().feedback.mode,
            self.exit_fade.get(),
            cx.listener(|this, _, window, cx| this.close_app_chooser(window, cx)),
        ))
    }

    #[cfg(test)]
    pub(super) fn app_chooser_rows(&self) -> Option<Vec<String>> {
        let chooser = self.app_chooser.as_ref()?;
        Some(
            chooser
                .rows
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    let mark = if i == chooser.cursor { "> " } else { "" };
                    match row {
                        ChooserRow::Header(Section::Suggested) => "# Suggested".to_owned(),
                        ChooserRow::Header(Section::All) => "# All Apps".to_owned(),
                        ChooserRow::App { app, default: true } => format!("{mark}{} (default)", app.name),
                        ChooserRow::App { app, .. } => format!("{mark}{}", app.name),
                    }
                })
                .collect(),
        )
    }
}

/// Open `targets` in `app` off the main thread (it checks the app is still there); a
/// failure goes to the status line.
pub(crate) fn open_with(targets: Vec<PathBuf>, app: PathBuf, cx: &mut App) {
    let effects = crate::effects::effects(cx);
    let task = cx.background_spawn(async move { effects.open_with(&targets, &app) });
    cx.spawn(async move |cx| {
        if let Err(error) = task.await {
            cx.update(|cx| crate::operations::message(error, true, cx));
        }
    })
    .detach();
}

/// The first app row at or after `from`, walking by `step` (1 or −1).
fn first_app(rows: &[ChooserRow], from: usize, step: isize) -> Option<usize> {
    let mut at = from as isize;
    while at >= 0 && (at as usize) < rows.len() {
        if matches!(rows[at as usize], ChooserRow::App { .. }) {
            return Some(at as usize);
        }
        at += step;
    }
    None
}

fn app_chooser_row(
    rows: &[ChooserRow],
    i: usize,
    selected: bool,
    theme: &crow_theme::Theme,
    cx: &mut Context<CrowWindow>,
) -> gpui::AnyElement {
    let muted = color(theme.role("fg-muted"));
    match &rows[i] {
        ChooserRow::Header(section) => div()
            .id(("app-chooser-row", i))
            .h(px(ROW))
            .px(px(10.))
            .flex()
            .items_end()
            .pb(px(6.))
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(muted)
            .child(match section {
                Section::Suggested => "Suggested",
                Section::All => "All Apps",
            })
            .into_any_element(),
        ChooserRow::App { app, default } => {
            // io-ok: render-time AppKit icon, cached by path like a row's (#47).
            let png = crow_macos::icon_png(&app.path, crow_fs::IconKind::Path, 20);
            let icon = png.and_then(crate::style::image_from_png);
            let label = if *default { format!("{} (default)", app.name) } else { app.name.clone() };
            let hover = color(theme.role("surface-raised"));
            div()
                .id(("app-chooser-row", i))
                .debug_selector(move || format!("app-chooser-row-{i}"))
                .role(Role::ListBoxOption)
                .aria_label(label.clone())
                .aria_selected(selected)
                .when(selected, |row| row.aria_active_descendant())
                .h(px(ROW))
                .px(px(10.))
                .rounded(px(8.))
                .flex()
                .items_center()
                .gap(px(10.))
                .when(selected, |row| row.bg(active_selection(theme)))
                .when(!selected, |row| row.hover(move |style| style.bg(hover)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(chooser) = &mut this.app_chooser {
                        chooser.cursor = i;
                    }
                    this.confirm_app_chooser(window, cx);
                }))
                .child(div().size(px(20.)).flex_none().children(icon.map(|icon| img(icon).size(px(20.)))))
                .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_size(px(14.)).child(label))
                .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str) -> OpenWithApp {
        OpenWithApp { path: PathBuf::from(format!("/Applications/{name}.app")), name: name.to_owned() }
    }

    fn names(rows: &[ChooserRow]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                ChooserRow::Header(section) => format!("# {section:?}"),
                ChooserRow::App { app, default: true } => format!("{}*", app.name),
                ChooserRow::App { app, .. } => app.name.clone(),
            })
            .collect()
    }

    #[test]
    fn suggested_apps_come_first_and_are_not_repeated() {
        let suggested = [app("TextEdit"), app("BBEdit")];
        let installed = [app("Safari"), app("BBEdit"), app("Calculator"), app("TextEdit")];
        let rows = chooser_rows("", &suggested, true, &installed);
        assert_eq!(names(&rows), ["# Suggested", "TextEdit*", "BBEdit", "# All", "Calculator", "Safari"]);
    }

    #[test]
    fn typing_narrows_both_parts_and_drops_an_empty_one() {
        let suggested = [app("TextEdit"), app("BBEdit")];
        let installed = [app("Safari"), app("Terminal"), app("TextEdit")];
        assert_eq!(names(&chooser_rows("saf", &suggested, true, &installed)), ["# All", "Safari"]);
        let rows = chooser_rows("te", &suggested, false, &installed);
        assert_eq!(rows.first(), Some(&ChooserRow::Header(Section::Suggested)));
        assert!(names(&rows).contains(&"TextEdit".to_owned()), "not marked default: {:?}", names(&rows));
        assert!(chooser_rows("zzz", &suggested, true, &installed).is_empty());
    }

    #[test]
    fn the_cursor_skips_section_titles() {
        let rows = chooser_rows("", &[app("A")], false, &[app("B")]);
        assert_eq!(first_app(&rows, 0, 1), Some(1));
        assert_eq!(first_app(&rows, 2, 1), Some(3));
        assert_eq!(first_app(&rows, 2, -1), Some(1));
        assert_eq!(first_app(&rows, 0, -1), None);
    }
}
