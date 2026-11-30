use std::{cell::{Cell, RefCell}, rc::Rc, sync::mpsc, thread, time::Duration};
use adw::prelude::*;
use gtk::glib;
use crate::{dashboards::{self, Dashboard, Gadget, Release}, jira::{Credentials, Issue, JiraClient, StatusCategory}};

const PAGE_PREFIX: &str = "jira-dashboard-";
pub(crate) const RELEASES_PAGE: &str = "jira-releases";
type OpenIssue = Rc<dyn Fn(&str)>;

fn background<T: Send + 'static>(
    job: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
    done: impl FnOnce(Result<T, String>) + 'static,
) {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || { let _ = sender.send(job().map_err(|e| e.to_string())); });
    let mut done = Some(done);
    glib::timeout_add_local(Duration::from_millis(80), move || {
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
            Err(mpsc::TryRecvError::Disconnected) => Err("Dashboard request stopped unexpectedly".to_owned()),
        };
        if let Some(done) = done.take() { done(result); }
        glib::ControlFlow::Break
    });
}

fn clear(container: &gtk::Box) {
    while let Some(child) = container.first_child() { container.remove(&child); }
}

fn label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label
}

fn heading(text: &str) -> gtk::Label {
    let label = label(text);
    label.add_css_class("title-3");
    label
}

fn note(container: &gtk::Box, text: &str) {
    let message = label(text);
    message.add_css_class("dim-label");
    container.append(&message);
}

fn issue_list(items: &[Issue], open: &OpenIssue) -> gtk::ListBox {
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    list.set_show_separators(true);
    list.set_activate_on_single_click(true);
    let keys: Vec<_> = items.iter().map(|issue| issue.key.clone()).collect();
    for issue in items {
        let row = gtk::ListBoxRow::new();
        row.set_activatable(true);
        let line = gtk::Box::new(gtk::Orientation::Vertical, 4);
        line.set_margin_top(8);
        line.set_margin_bottom(8);
        line.set_margin_start(10);
        line.set_margin_end(10);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let key = label(&issue.key);
        key.add_css_class("heading");
        key.add_css_class("accent");
        top.append(&key);
        let status = gtk::Label::new(Some(&issue.status));
        status.add_css_class("dim-label");
        status.set_hexpand(true);
        status.set_xalign(1.0);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        top.append(&status);
        line.append(&top);
        let summary = gtk::Label::new(Some(&issue.summary));
        summary.set_xalign(0.0);
        summary.set_ellipsize(gtk::pango::EllipsizeMode::End);
        summary.set_tooltip_text(Some(&issue.summary));
        line.append(&summary);
        let fix_versions = issue.fix_versions.join(", ");
        let details = [issue.assignee.as_str(), fix_versions.as_str()]
            .into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
        if !details.is_empty() {
            let meta = gtk::Label::new(Some(&details));
            meta.add_css_class("dim-label");
            meta.add_css_class("caption");
            meta.set_xalign(0.0);
            meta.set_ellipsize(gtk::pango::EllipsizeMode::End);
            line.append(&meta);
        }
        row.set_child(Some(&line));
        list.append(&row);
    }
    let open = open.clone();
    list.connect_row_activated(move |_, row| {
        if let Some(key) = keys.get(row.index() as usize) { open(key); }
    });
    list
}

fn issues(container: &gtk::Box, items: &[Issue], open: &OpenIssue, preview: bool) {
    if items.is_empty() { note(container, "No matching issues."); return; }
    let count = if preview { items.len().min(5) } else { items.len() };
    let list = issue_list(&items[..count], open);
    container.append(&list);
    if count < items.len() {
        let remaining = issue_list(&items[count..], open);
        remaining.set_visible(false);
        container.append(&remaining);
        let expand_label = if items.len() >= 500 { "Show first 500 issues".to_owned() } else { format!("Show all {} issues", items.len()) };
        let toggle = gtk::Button::with_label(&expand_label);
        toggle.add_css_class("flat");
        toggle.connect_clicked(move |button| {
            let expanded = !remaining.is_visible();
            remaining.set_visible(expanded);
            if expanded { button.set_label("Show fewer issues"); }
            else { button.set_label(&expand_label); }
        });
        container.append(&toggle);
    }
}

pub(crate) fn page_name(id: &str) -> String { format!("{PAGE_PREFIX}{id}") }

fn existing(tabs: &adw::TabView, id: &str) -> Option<adw::TabPage> {
    let name = page_name(id);
    (0..tabs.n_pages()).map(|i| tabs.nth_page(i))
        .find(|page| page.child().widget_name() == name.as_str())
}

pub fn close_one(tabs: &adw::TabView, id: &str) {
    if let Some(page) = existing(tabs, id) { tabs.close_page(&page); }
}

pub fn close(tabs: &adw::TabView) {
    let pages: Vec<_> = (0..tabs.n_pages()).map(|i| tabs.nth_page(i))
        .filter(|page| {
            let name = page.child().widget_name();
            name.starts_with(PAGE_PREFIX) || name == RELEASES_PAGE
        }).collect();
    for page in pages { tabs.close_page(&page); }
}

#[derive(Clone)]
struct View {
    account: Credentials,
    dashboard: Dashboard,
    body: glib::WeakRef<gtk::Box>,
    open_issue: OpenIssue,
    generation: Rc<Cell<u64>>,
}

impl View {
    fn render(&self) {
        let Some(body) = self.body.upgrade() else { return; };
        self.generation.set(self.generation.get().wrapping_add(1));
        let generation = self.generation.get();
        let dashboard = self.dashboard.clone();
        clear(&body);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = heading(&dashboard.name);
        title.remove_css_class("title-3");
        title.add_css_class("title-1");
        title.set_hexpand(true);
        header.append(&title);
        let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
        refresh.add_css_class("flat");
        refresh.set_tooltip_text(Some("Refresh dashboard"));
        let url = format!("{}/jira/dashboards/{}", self.account.base_url, dashboard.id);
        let browser = gtk::LinkButton::with_label(&url, "Open in Jira");
        header.append(&refresh);
        header.append(&browser);
        body.append(&header);
        let view = self.clone();
        refresh.connect_clicked(move |_| view.render());

        let gadgets = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.append(&gadgets);
        note(&gadgets, "Loading Jira gadgets…");
        let account = self.account.clone();
        let id = dashboard.id;
        let view = self.clone();
        let gadgets = gadgets.downgrade();
        background(move || dashboards::gadgets(&JiraClient::new(account)?, &id), move |result| {
            if view.generation.get() != generation { return; }
            let Some(container) = gadgets.upgrade() else { return; };
            clear(&container);
            match result {
                Ok(items) if items.is_empty() => note(&container, "No dashboard gadgets returned by Jira."),
                Ok(items) => {
                    let mut unsupported = Vec::new();
                    let mut columns = std::collections::BTreeMap::<u64, gtk::Box>::new();
                    for Gadget { title, data, column } in items {
                        match data {
                            Ok(items) => {
                                let (card, content) = widget_card();
                                let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                                let title = heading(&title);
                                title.set_hexpand(true);
                                header.append(&title);
                                let count = gtk::Label::new(Some(&if items.len() >= 500 {
                                    "500+ issues".to_owned()
                                } else { format!("{} issues", items.len()) }));
                                count.add_css_class("dim-label");
                                count.set_valign(gtk::Align::Start);
                                header.append(&count);
                                content.append(&header);
                                content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
                                issues(&content, &items, &view.open_issue, true);
                                columns.entry(column).or_insert_with(|| {
                                    let column = gtk::Box::new(gtk::Orientation::Vertical, 12);
                                    column.set_hexpand(true);
                                    column.set_valign(gtk::Align::Start);
                                    column
                                }).append(&card);
                            }
                            Err(error) => unsupported.push((title, error)),
                        }
                    }
                    if columns.is_empty() && !unsupported.is_empty() {
                        let empty = adw::StatusPage::builder()
                            .icon_name("view-grid-symbolic")
                            .title("No supported gadgets")
                            .description("Open the original dashboard in Jira to view its content.")
                            .build();
                        container.append(&empty);
                    }
                    // Respect Jira's column assignment without adding fabricated
                    // widgets. Each column stacks cards independently.
                    let grid = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                    grid.set_homogeneous(true);
                    for column in columns.into_values() { grid.append(&column); }
                    if grid.first_child().is_some() { container.append(&grid); }
                    if !unsupported.is_empty() {
                        let expander = gtk::Expander::new(Some(&format!("Unavailable gadgets ({})", unsupported.len())));
                        let details = gtk::Box::new(gtk::Orientation::Vertical, 8);
                        details.set_margin_top(8);
                        for (title, error) in unsupported {
                            let line = label(&title);
                            line.add_css_class("heading");
                            details.append(&line);
                            note(&details, &error);
                        }
                        expander.set_child(Some(&details));
                        container.append(&expander);
                    }
                }
                Err(error) => note(&container, &format!("Could not load gadgets: {error}")),
            }
        });
    }
}

fn widget_card() -> (gtk::Box, gtk::Box) {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
    card.add_css_class("card");
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(14);
    content.set_margin_bottom(14);
    content.set_margin_start(16);
    content.set_margin_end(16);
    card.append(&content);
    (card, content)
}

fn page_body() -> gtk::Box {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 16);
    body.set_margin_top(20);
    body.set_margin_start(24);
    body.set_margin_end(24);
    body.set_margin_bottom(20);
    body.set_hexpand(true);
    body
}

pub fn show(tabs: &adw::TabView, account: Credentials, dashboard: Dashboard, open_issue: OpenIssue) {
    if let Some(page) = existing(tabs, &dashboard.id) {
        tabs.set_selected_page(&page);
        return;
    }
    let body = page_body();
    let scroll = gtk::ScrolledWindow::builder().hexpand(true).vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never).child(&body).build();
    scroll.set_widget_name(&page_name(&dashboard.id));
    let page = tabs.append(&scroll);
    page.set_title(&dashboard.name);
    tabs.set_selected_page(&page);
    let view = View {
        account, dashboard, body: body.downgrade(), open_issue, generation: Rc::new(Cell::new(0)),
    };
    view.render();
}

#[derive(Clone)]
pub struct ReleasesView {
    projects: Rc<RefCell<Vec<String>>>,
    load: Rc<dyn Fn()>,
}

impl ReleasesView {
    pub fn set_projects(&self, mut projects: Vec<String>) {
        projects.sort();
        projects.dedup();
        if *self.projects.borrow() == projects { return; }
        *self.projects.borrow_mut() = projects;
        (self.load)();
    }
}

pub fn show_releases(tabs: &adw::TabView, account: Credentials, mut projects: Vec<String>, open: OpenIssue,
    controller: &RefCell<Option<ReleasesView>>,
) {
    if let Some(page) = (0..tabs.n_pages()).map(|i| tabs.nth_page(i))
        .find(|page| page.child().widget_name() == RELEASES_PAGE) {
        tabs.set_selected_page(&page);
        if let Some(view) = controller.borrow().as_ref() { view.set_projects(projects); }
        return;
    }
    projects.sort();
    projects.dedup();
    let root = page_body();
    root.set_widget_name(RELEASES_PAGE);
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let title = label("Releases");
    title.add_css_class("title-1");
    title.set_hexpand(true);
    header.append(&title);
    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.add_css_class("flat");
    refresh.set_tooltip_text(Some("Refresh releases"));
    header.append(&refresh);
    root.append(&header);
    let split = gtk::Paned::new(gtk::Orientation::Horizontal);
    split.set_vexpand(true);
    split.set_position(320);
    split.set_resize_start_child(false);
    split.set_shrink_start_child(false);
    let versions = gtk::Box::new(gtk::Orientation::Vertical, 10);
    versions.set_width_request(240);
    versions.set_margin_end(12);
    let results = gtk::Box::new(gtk::Orientation::Vertical, 10);
    results.set_margin_start(12);
    let left = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true).child(&versions).build();
    let right = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never)
        .hexpand(true).vexpand(true).child(&results).build();
    split.set_start_child(Some(&left));
    split.set_end_child(Some(&right));
    root.append(&split);
    let page = tabs.append(&root);
    page.set_title("Releases");
    tabs.set_selected_page(&page);
    let projects = Rc::new(RefCell::new(projects));
    let request = Rc::new(Cell::new(0u64));
    let filters = Rc::new(Cell::new((false, false)));
    let load: Rc<dyn Fn()> = {
        let versions = versions.downgrade();
        let results = results.downgrade();
        let projects = projects.clone();
        Rc::new(move || {
            let (Some(versions), Some(results)) = (versions.upgrade(), results.upgrade()) else { return; };
            request.set(request.get().wrapping_add(1));
            clear(&versions);
            clear(&results);
            let projects = projects.borrow().clone();
            if projects.is_empty() {
                note(&versions, "No projects selected. Configure projects on the unified board.");
                return;
            }
            load_releases(&versions, &results, &account, projects, &open, &request, &filters);
        })
    };
    {
        let load = load.clone();
        refresh.connect_clicked(move |_| load());
    }
    *controller.borrow_mut() = Some(ReleasesView { projects, load: load.clone() });
    load();
}

pub fn add_dialog(parent: &impl IsA<gtk::Window>, account: Credentials, saved: Vec<Dashboard>, add_dashboard: Rc<dyn Fn(Dashboard) -> bool>) {
    let window = gtk::Window::builder().title("Add dashboard").transient_for(parent)
        .modal(true).default_width(440).resizable(false).build();
    crate::dialog::close_on_escape(&window);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    content.append(&label("Choose a Jira dashboard"));
    let chooser = gtk::DropDown::from_strings(&["Loading dashboards…"]);
    chooser.set_sensitive(false);
    content.append(&chooser);
    let add = gtk::Button::with_label("Add dashboard");
    add.set_sensitive(false);
    content.append(&add);
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    content.append(&label("Or paste a dashboard URL or ID"));
    let entry = gtk::Entry::builder().placeholder_text("Dashboard URL or ID").build();
    content.append(&entry);
    let add_url = gtk::Button::with_label("Add from URL");
    content.append(&add_url);
    let message = label("");
    content.append(&message);
    window.set_child(Some(&content));

    let available = Rc::new(RefCell::new(Vec::<Dashboard>::new()));
    {
        let available = available.clone();
        let chooser = chooser.downgrade();
        let window = window.downgrade();
        let callback = add_dashboard.clone();
        add.connect_clicked(move |_| {
            let Some(chooser) = chooser.upgrade() else { return; };
            let selected = available.borrow().get(chooser.selected() as usize).cloned();
            if let Some(dashboard) = selected && callback(dashboard)
                && let Some(window) = window.upgrade() { window.close(); }
        });
    }
    {
        let entry = entry.downgrade();
        let message = message.downgrade();
        let window = window.downgrade();
        let account = account.clone();
        let callback = add_dashboard;
        add_url.connect_clicked(move |button| {
            let Some(entry) = entry.upgrade() else { return; };
            let id = match dashboards::parse_dashboard_id(&entry.text(), &account.base_url) {
                Ok(id) => id,
                Err(error) => {
                    if let Some(message) = message.upgrade() { message.set_text(&error.to_string()); }
                    return;
                }
            };
            button.set_sensitive(false);
            let button = button.downgrade();
            let account = account.clone();
            let callback = callback.clone();
            let message = message.clone();
            let window = window.clone();
            background(move || dashboards::by_id(&JiraClient::new(account)?, &id), move |result| {
                let Some(window) = window.upgrade() else { return; };
                if !window.is_visible() { return; }
                if let Some(button) = button.upgrade() { button.set_sensitive(true); }
                match result {
                    Ok(dashboard) => if callback(dashboard) { window.close(); },
                    Err(error) => if let Some(message) = message.upgrade() { message.set_text(&error); },
                }
            });
        });
    }
    let chooser = chooser.downgrade();
    let add = add.downgrade();
    let message = message.downgrade();
    background(move || dashboards::list(&JiraClient::new(account)?), move |result| {
        let (Some(chooser), Some(add), Some(message)) = (chooser.upgrade(), add.upgrade(), message.upgrade()) else { return; };
        match result {
            Ok(items) => {
                let items: Vec<_> = items.into_iter().filter(|d| !saved.iter().any(|s| s.id == d.id)).collect();
                if items.is_empty() {
                    chooser.set_model(Some(&gtk::StringList::new(&["No more dashboards"])));
                    return;
                }
                let names: Vec<_> = items.iter().map(|d| d.name.as_str()).collect();
                chooser.set_model(Some(&gtk::StringList::new(&names)));
                chooser.set_selected(0);
                chooser.set_sensitive(true);
                add.set_sensitive(true);
                *available.borrow_mut() = items;
            }
            Err(error) => message.set_text(&format!("Could not list dashboards: {error}")),
        }
    });
    window.present();
}
fn date_label(date: &str) -> String {
    if date.is_empty() { return "No release date".to_owned(); }
    let parts: Vec<_> = date.split('-').collect();
    if parts.len() == 3 { format!("{}.{}.{}", parts[2], parts[1], parts[0]) } else { date.to_owned() }
}

fn compact_cell(text: &str, width: i32) -> gtk::Label {
    let cell = gtk::Label::new(Some(text));
    cell.set_xalign(0.0);
    cell.set_ellipsize(gtk::pango::EllipsizeMode::End);
    if width > 0 { cell.set_width_request(width); cell.set_max_width_chars(1); }
    else { cell.set_hexpand(true); cell.set_max_width_chars(1); }
    cell.set_tooltip_text(Some(text));
    cell
}

fn release_table(items: &[Issue], open: &OpenIssue) -> gtk::Box {
    let table = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    header.add_css_class("release-table-header");
    for (name, width) in [("ID", 88), ("Status", 126), ("Summary", 0), ("Assignee", 140)] {
        header.append(&compact_cell(name, width));
    }
    table.append(&header);
    let list = gtk::ListBox::new();
    list.add_css_class("release-table");
    list.set_selection_mode(gtk::SelectionMode::None);
    list.set_show_separators(true);
    list.set_activate_on_single_click(true);
    let keys: Vec<_> = items.iter().map(|issue| issue.key.clone()).collect();
    for issue in items {
        let row = gtk::ListBoxRow::new();
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        line.add_css_class("release-table-line");
        let key = compact_cell(&issue.key, 88);
        key.add_css_class("heading");
        line.append(&key);
        let status_slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        status_slot.set_width_request(126);
        let status = gtk::Label::new(Some(&issue.status));
        status.set_max_width_chars(15);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        status.set_tooltip_text(Some(&issue.status));
        status.set_halign(gtk::Align::Start);
        status.set_valign(gtk::Align::Center);
        status.add_css_class("release-status");
        status.add_css_class(match issue.status_category {
            Some(StatusCategory::Done) => "release-done",
            Some(StatusCategory::InProgress) => "release-progress",
            _ => "release-todo",
        });
        status_slot.append(&status);
        line.append(&status_slot);
        line.append(&compact_cell(&issue.summary, 0));
        let assignee = compact_cell(if issue.assignee.is_empty() { "Unassigned" } else { &issue.assignee }, 140);
        assignee.add_css_class("dim-label");
        line.append(&assignee);
        row.set_child(Some(&line));
        list.append(&row);
    }
    let open = open.clone();
    list.connect_row_activated(move |_, row| {
        if let Some(key) = keys.get(row.index() as usize) { open(key); }
    });
    table.append(&list);
    table
}

struct ReleaseBugQuery {
    account: Credentials,
    id: String,
    name: String,
    date: String,
    open: OpenIssue,
    project_request: Rc<Cell<u64>>,
    generation: u64,
    filters: Rc<Cell<(bool, bool)>>,
}

fn render_release_bugs(results: &gtk::Box, query: ReleaseBugQuery) {
    let ReleaseBugQuery { account, id, name, date, open, project_request, generation, filters } = query;
    clear(results);
    let (card, content) = widget_card();
    let title = heading(&name);
    title.remove_css_class("title-3");
    title.add_css_class("title-2");
    content.append(&title);
    let release_date = label(&date_label(&date));
    release_date.add_css_class("heading");
    release_date.add_css_class("release-date");
    content.append(&release_date);
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let mine = gtk::CheckButton::with_label("My bugs");
    let open_only = gtk::CheckButton::with_label("Not done");
    let (m, o) = filters.get();
    mine.set_active(m);
    open_only.set_active(o);
    toolbar.append(&mine);
    toolbar.append(&open_only);
    let count = gtk::Label::new(None);
    count.set_hexpand(true);
    count.set_xalign(1.0);
    count.add_css_class("dim-label");
    toolbar.append(&count);
    content.append(&toolbar);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.append(&body);
    results.append(&card);
    let bug_request = Rc::new(Cell::new(0u64));
    let load: Rc<dyn Fn()> = {
        let body = body.downgrade();
        let count = count.downgrade();
        let mine = mine.downgrade();
        let open_only = open_only.downgrade();
        Rc::new(move || {
            if project_request.get() != generation { return; }
            let (Some(body), Some(count), Some(mine), Some(open_only)) =
                (body.upgrade(), count.upgrade(), mine.upgrade(), open_only.upgrade()) else { return; };
            let (m, o) = (mine.is_active(), open_only.is_active());
            filters.set((m, o));
            bug_request.set(bug_request.get().wrapping_add(1));
            let bug_generation = bug_request.get();
            clear(&body);
            count.set_text("");
            note(&body, "Loading bugs…");
            let account = account.clone();
            let id = id.clone();
            let open = open.clone();
            let project_request = project_request.clone();
            let bug_request = bug_request.clone();
            let body = body.downgrade();
            let count = count.downgrade();
            background(move || dashboards::release_bugs(&JiraClient::new(account)?, &id, m, o), move |result| {
                if project_request.get() != generation || bug_request.get() != bug_generation { return; }
                let (Some(body), Some(count)) = (body.upgrade(), count.upgrade()) else { return; };
                clear(&body);
                match result {
                    Ok(items) => {
                        count.set_text(&format!("{} bugs{}", items.len(), if items.len() >= 500 { " (first 500)" } else { "" }));
                        if items.is_empty() { note(&body, "No matching bugs."); }
                        else { body.append(&release_table(&items, &open)); }
                    }
                    Err(error) => note(&body, &format!("Could not load bugs: {error}")),
                }
            });
        })
    };
    for button in [&mine, &open_only] {
        let load = load.clone();
        button.connect_toggled(move |_| load());
    }
    load();
}

fn load_releases(
    versions: &gtk::Box, results: &gtk::Box, account: &Credentials, projects: Vec<String>,
    open: &OpenIssue, request: &Rc<Cell<u64>>, filters: &Rc<Cell<(bool, bool)>>,
) {
    versions.append(&heading("Unreleased versions"));
    note(versions, "Loading releases…");
    note(results, "Select a version to see its bugs.");
    let account = account.clone();
    let multiple_projects = projects.len() > 1;
    let versions = versions.downgrade();
    let results = results.downgrade();
    let worker_account = account.clone();
    let open = open.clone();
    let request = request.clone();
    let filters = filters.clone();
    let generation = request.get();
    background(move || {
        let client = JiraClient::new(worker_account)?;
        let mut releases = Vec::new();
        let mut errors = Vec::new();
        for project in projects {
            match dashboards::releases(&client, &project) {
                Ok(items) => releases.extend(items),
                Err(error) => errors.push(format!("{project}: {error}")),
            }
        }
        dashboards::sort_releases(&mut releases);
        Ok((releases, errors))
    }, move |result| {
        if request.get() != generation { return; }
        let Some(versions) = versions.upgrade() else { return; };
        clear(&versions);
        versions.append(&heading("Unreleased versions"));
        let (releases, errors) = match result {
            Ok(data) => data,
            Err(error) => { note(&versions, &format!("Could not load releases: {error}")); return; }
        };
        for error in &errors { note(&versions, &format!("Could not load {error}")); }
        if releases.is_empty() {
            if errors.is_empty() { note(&versions, "No unreleased versions."); }
            return;
        }
        let today = glib::DateTime::now_local().ok()
            .and_then(|date| date.format("%Y-%m-%d").ok()).map(|date| date.to_string());
        let next_date = today.as_ref().and_then(|today| releases.iter()
            .filter(|r| !r.date.is_empty() && r.date.as_str() >= today.as_str())
            .map(|r| r.date.clone()).min());
        let list = gtk::ListBox::new();
        list.add_css_class("boxed-list");
        list.add_css_class("release-versions");
        list.set_selection_mode(gtk::SelectionMode::Single);
        list.set_activate_on_single_click(true);
        let mut initial = None;
        for (index, Release { project, id, name, date }) in releases.into_iter().enumerate() {
            let overdue = today.as_ref().is_some_and(|today| !date.is_empty() && date.as_str() < today.as_str());
            let next = next_date.as_ref() == Some(&date);
            if next && initial.is_none() { initial = Some(index as i32); }
            let row = adw::ActionRow::builder().title(&name).activatable(true).build();
            row.set_use_markup(false);
            if multiple_projects { row.set_subtitle(&project); }
            let suffix = gtk::Box::new(gtk::Orientation::Vertical, 3);
            suffix.set_valign(gtk::Align::Center);
            let date_text = label(&date_label(&date));
            date_text.set_xalign(1.0);
            date_text.add_css_class("heading");
            if overdue { date_text.add_css_class("release-overdue"); }
            else if next { date_text.add_css_class("release-next"); }
            else if date.is_empty() { date_text.add_css_class("dim-label"); }
            suffix.append(&date_text);
            if overdue || next {
                let tag = label(if overdue { "Overdue" } else { "Next release" });
                tag.set_xalign(1.0);
                tag.add_css_class("caption");
                tag.add_css_class(if overdue { "release-overdue" } else { "release-next" });
                suffix.append(&tag);
            }
            row.add_suffix(&suffix);
            let account = account.clone();
            let results = results.clone();
            let request = request.clone();
            let open = open.clone();
            let filters = filters.clone();
            row.connect_activated(move |_| {
                if request.get() != generation { return; }
                let Some(results) = results.upgrade() else { return; };
                let title = if multiple_projects { format!("{project} · {name}") } else { name.clone() };
                render_release_bugs(&results, ReleaseBugQuery {
                    account: account.clone(), id: id.clone(), name: title, date: date.clone(),
                    open: open.clone(), project_request: request.clone(), generation, filters: filters.clone(),
                });
            });
            list.append(&row);
        }
        versions.append(&list);
        if let Some(row) = list.row_at_index(initial.unwrap_or(0)) {
            list.select_row(Some(&row));
            if let Ok(row) = row.downcast::<adw::ActionRow>() { row.emit_by_name::<()>("activated", &[]); }
        }
    });
}
