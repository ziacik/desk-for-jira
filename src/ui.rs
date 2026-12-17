use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::mpsc::{self, Sender},
    thread,
    time::Duration,
};

use adw::prelude::*;
use gtk::glib;

use crate::{
    chip_wrap,
    development,
    pull_requests,
    pr_review,
    issue_detail,
    jira_inbox,
    command_palette::{self, PaletteCommand, PaletteItem},
    jira::{Attachment, AuthMode, Credentials, Issue, IssueComment, IssueTransition, JiraClient, JiraTransitionError, LinkedIssue, Project, ProjectStatus, StatusCategory},
    transition_ui,
    preferences::{self, BoardSettings, IssueScope, UiLayout, ViewSettings},
    secrets,
    zoom,
};

const COLUMN_WIDTH: i32 = 302;
const COLLAPSED_COLUMN_WIDTH: i32 = 116;
const COLUMN_TONE_COUNT: usize = 5;

fn column_tone_index(position: usize) -> usize {
    position % COLUMN_TONE_COUNT
}

#[derive(Clone)]
struct Ui {
    window: adw::ApplicationWindow,
    toast: adw::ToastOverlay,
    header_title: adw::WindowTitle,
    spinner: gtk::Spinner,
    status: gtk::Label,
    projects_label: gtk::Label,
    sidebar_projects: gtk::Box,
    sidebar_dashboards: gtk::Box,
    sidebar_releases: gtk::Button,
    releases_view: Rc<RefCell<Option<crate::dashboard_ui::ReleasesView>>>,
    project_filter: Rc<RefCell<Option<String>>>,
    connect_button: gtk::Button,
    disconnect_button: gtk::Button,
    refresh_button: gtk::Button,
    manage_projects_button: gtk::Button,
    manage_columns_button: gtk::Button,
    manage_worktree_visibility_button: gtk::Button,
    palette_button: gtk::Button,
    worktrees_button: gtk::Button,
    activity_button: gtk::Button,
    pr_review_button: gtk::Button,
    inbox_button: gtk::Button,
    inbox_count: gtk::Label,
    inbox_polling: Rc<Cell<bool>>,
    palette_window: Rc<RefCell<Option<gtk::Window>>>,
    pending_direct_issue: Rc<RefCell<Option<String>>>,
    search: gtk::SearchEntry,
    center_title: gtk::Label,
    board_box: gtk::Box,
    pinned_section: gtk::Box,
    pinned_box: gtk::Box,
    pinned_scroll: gtk::ScrolledWindow,
    pinned_count: gtk::Label,
    detail_box: gtk::Box,
    local_label_chips: Rc<RefCell<chip_wrap::ChipWrap>>,
    development: development::DevelopmentPanel,
    pull_requests: pull_requests::PullRequestsPanel,
    comments_box: Rc<RefCell<gtk::Box>>,
    comments_request: Rc<Cell<u64>>,
    children_box: Rc<RefCell<gtk::Box>>,
    linked_issues_box: Rc<RefCell<gtk::Box>>,
    children_request: Rc<Cell<u64>>,
    detail_actions: gtk::Box,
    detail_request: Rc<Cell<u64>>,
    transition_busy: Rc<Cell<bool>>,
    transition_form: Rc<RefCell<Option<transition_ui::TransitionForm>>>,
    detail_panel: gtk::Box,
    detail_heading: gtk::Label,
    history_back: gtk::Button,
    history_forward: gtk::Button,
    issue_history: Rc<RefCell<IssueHistory>>,
    open_in_jira: gtk::Button,
    pin_detail: gtk::Button,
    state: Rc<RefCell<State>>,
    saved_detail_width: Rc<Cell<i32>>,
    restoring_detail_width: Rc<Cell<bool>>,
    layout: Rc<RefCell<UiLayout>>,
    layout_save_timer: Rc<RefCell<Option<glib::SourceId>>>,
    inner_split: gtk::Paned,
    tabs: adw::TabView,
    board_tab: adw::TabPage,
    image_slots: Rc<RefCell<issue_detail::ImageSlots>>,
    events: Sender<Event>,
    selected_issue: Rc<RefCell<Option<String>>>,
    remembered_issue: Rc<RefCell<Option<String>>>,
    selected_button: Rc<RefCell<Option<gtk::Button>>>,
    collapsed_columns: Rc<RefCell<HashSet<String>>>,
    mine_filter: gtk::ToggleButton,
    unassigned_filter: gtk::ToggleButton,
    all_filter: gtk::ToggleButton,
    sprint_filter: gtk::CheckButton,
    restoring_view: Rc<Cell<bool>>,
}

const ISSUE_HISTORY_LIMIT: usize = 100;

/// Per-window navigation, independent of the board's scope and short recent-issue cache.
#[derive(Default)]
struct IssueHistory {
    entries: Vec<Issue>,
    cursor: Option<usize>,
}

impl IssueHistory {
    fn visit(&mut self, issue: &Issue) {
        if let Some(cursor) = self.cursor {
            if self.entries[cursor].key == issue.key {
                // Reopening the current issue refreshes its cached data, not the history.
                self.entries[cursor] = issue.clone();
                return;
            }
            // Opening a different issue after Back discards the forward branch.
            self.entries.truncate(cursor + 1);
        }
        self.entries.push(issue.clone());
        if self.entries.len() > ISSUE_HISTORY_LIMIT {
            self.entries.remove(0);
        }
        self.cursor = Some(self.entries.len() - 1);
    }

    fn can_go_back(&self) -> bool {
        self.cursor.is_some_and(|cursor| cursor > 0)
    }

    fn can_go_forward(&self) -> bool {
        self.cursor.is_some_and(|cursor| cursor + 1 < self.entries.len())
    }

    fn back(&mut self) -> Option<Issue> {
        let cursor = self.cursor?.checked_sub(1)?;
        self.cursor = Some(cursor);
        self.entries.get(cursor).cloned()
    }

    fn forward(&mut self) -> Option<Issue> {
        let cursor = self.cursor? + 1;
        let issue = self.entries.get(cursor)?.clone();
        self.cursor = Some(cursor);
        Some(issue)
    }

    fn update_status(&mut self, key: &str, status: &str, status_id: &str, category: Option<StatusCategory>) {
        for issue in self.entries.iter_mut().filter(|issue| issue.key == key) {
            issue.status = status.to_owned();
            if !status_id.is_empty() {
                issue.status_id = status_id.to_owned();
            }
            issue.status_category = category;
        }
    }
}

/// Only a deliberate, predominantly horizontal two-finger scroll changes issues.
/// GTK reports touchpad scrolling as smooth scroll events, not GestureSwipe.
const ISSUE_SWIPE_THRESHOLD: f64 = 80.0;

#[derive(Default)]
struct IssueSwipe {
    horizontal: f64,
    vertical: f64,
    active: bool,
}

impl IssueSwipe {
    fn begin(&mut self) {
        *self = Self { active: true, ..Self::default() };
    }

    fn update(&mut self, dx: f64, dy: f64, surface_units: bool) {
        if self.active && surface_units {
            self.horizontal += dx;
            self.vertical += dy;
        }
    }

    /// Returns true for Back and false for Forward, at most once per swipe.
    fn finish(&mut self) -> Option<bool> {
        let dx = self.horizontal;
        let dy = self.vertical;
        let active = self.active;
        *self = Self::default();

        if active && dx.abs() >= ISSUE_SWIPE_THRESHOLD && dx.abs() > dy.abs() * 1.5 {
            // GTK uses positive dx for scrolling towards the right: the
            // same direction as libadwaita's Back navigation gesture.
            Some(dx > 0.0)
        } else {
            None
        }
    }
}

impl IssueScope {
    fn jql(self) -> Option<&'static str> {
        match self {
            Self::Mine => Some("assignee = currentUser()"),
            Self::Unassigned => Some("assignee IS EMPTY"),
            Self::All => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct BoardKey {
    projects: Vec<String>,
    scope: IssueScope,
    active_sprint_only: bool,
}

#[derive(Default)]
struct State {
    account: Option<Credentials>,
    projects: Vec<Project>,
    settings: BoardSettings,
    statuses: Vec<ProjectStatus>,
    worktree_visibility: preferences::WorktreeVisibility,
    primary_transitions: preferences::PrimaryTransitions,
    issues: Vec<Issue>,
    pinned_issues: Vec<Issue>,
    recent_issues: Vec<Issue>,
    inbox: jira_inbox::Feed,
    issue_scope: IssueScope,
    active_sprint_only: bool,
    issue_cache: HashMap<BoardKey, Vec<Issue>>,
    status_cache: HashMap<Vec<String>, Vec<ProjectStatus>>,
    loading_boards: HashSet<BoardKey>,
    generation: u64,
    busy: bool,
}

struct Loaded {
    user: String,
    projects: Result<Vec<Project>, String>,
}

struct BoardData {
    statuses: Vec<ProjectStatus>,
    issues: Vec<Issue>,
    pinned_issues: Vec<Issue>,
    pinned_error: Option<String>,
}

impl State {
    fn board_key(&self) -> BoardKey {
        BoardKey {
            projects: self.settings.projects.clone(),
            scope: self.issue_scope,
            active_sprint_only: self.active_sprint_only,
        }
    }

    fn cached_board(&self, key: &BoardKey) -> Option<BoardData> {
        Some(BoardData {
            statuses: self.status_cache.get(&key.projects)?.clone(),
            issues: self.issue_cache.get(key)?.clone(),
            pinned_issues: self.pinned_issues.clone(),
            pinned_error: None,
        })
    }

    fn cache_board(&mut self, key: BoardKey, data: &BoardData) {
        self.status_cache.insert(key.projects.clone(), data.statuses.clone());
        self.issue_cache.insert(key, data.issues.clone());
    }

    fn clear_board_cache(&mut self) {
        self.issue_cache.clear();
        self.status_cache.clear();
        self.loading_boards.clear();
    }
}

#[derive(Debug)]
struct TransitionFailure {
    message: String,
    worklog_recorded: bool,
    validation_failed: bool,
    field_keys: Vec<String>,
}

enum Event {
    Stored(Result<Option<Credentials>, String>),
    Loaded(u64, Credentials, Result<Loaded, String>),
    BoardLoaded(u64, BoardKey, Result<BoardData, String>),
    RememberedIssueLoaded(u64, String, Result<Vec<Issue>, String>),
    PaletteIssueLoaded(u64, String, Box<Result<Issue, String>>),
    OpenLinkedIssue(String),
    ActivityChanged,
    InboxFetched(u64, Result<Vec<jira_inbox::Entry>, String>),
    ImageLoaded(u64, String, String, Result<Vec<u8>, String>),
    CommentsLoaded(u64, u64, String, Result<Vec<IssueComment>, String>),
    ChildrenLoaded(u64, u64, String, Result<Vec<Issue>, String>),
    LinkedIssuesLoaded(u64, u64, String, Result<Vec<LinkedIssue>, String>),
    TransitionsLoaded(u64, u64, String, Result<Vec<IssueTransition>, String>),
    TransitionFinished(u64, String, IssueTransition, Result<(), TransitionFailure>),
    Disconnected(u64, Result<(), String>),
}

pub fn run() -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id("com.github.ziacik.DeskForJira")
        .build();
    app.connect_activate(build_ui);
    app.run()
}

// One helper for consistent icon/text alignment across all issue-scope filters.
fn scope_button(label: &str, icon: &impl IsA<gtk::Widget>) -> gtk::ToggleButton {
    let button = gtk::ToggleButton::new();
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    content.add_css_class("scope-button-content");
    icon.set_valign(gtk::Align::Center);
    content.append(icon);
    content.append(&gtk::Label::new(Some(label)));
    button.set_child(Some(&content));
    button.update_property(&[gtk::accessible::Property::Label(label)]);
    button
}

// Exactly one set of native controls is visible. The selected tab is
// deliberately irrelevant: the strip remains mapped across page switches.
fn window_controls_visibility(n_pages: i32, detail_visible: bool) -> (bool, bool, bool) {
    let show_strip = n_pages > 1;
    (!show_strip && !detail_visible, !show_strip && detail_visible, show_strip)
}

// A question mark clearly denotes issues with no assignee.
fn unassigned_scope_icon() -> gtk::Label {
    let icon = gtk::Label::new(Some("?"));
    icon.add_css_class("unassigned-question");
    icon.set_xalign(0.5);
    icon
}

fn build_ui(app: &adw::Application) {
    let initial_layout = preferences::load_layout().unwrap_or_else(|error| {
        eprintln!("Could not load UI layout: {error}");
        UiLayout::default()
    });
    let layout = Rc::new(RefCell::new(initial_layout.clone()));
    let layout_save_timer = Rc::new(RefCell::new(None::<glib::SourceId>));
    let state = Rc::new(RefCell::new(State::default()));
    let (sender, receiver) = mpsc::channel();
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Desk for Jira")
        .default_width(initial_layout.window_width)
        .default_height(initial_layout.window_height)
        .width_request(960)
        .height_request(580)
        .build();

    // Keep a complete set of native window controls even on desktops whose
    // GTK decoration layout omits them (for example, tiling configurations).
    const WINDOW_DECORATION_LAYOUT: &str = ":minimize,maximize,close";

    // Each split pane owns its own header so backgrounds and dividers continue
    // uninterrupted from the top of the window.
    let header = adw::HeaderBar::new();
    header.add_css_class("pane-header");
    header.add_css_class("board-pane-header");
    header.set_show_start_title_buttons(false);
    header.set_show_end_title_buttons(false);
    let board_controls = gtk::WindowControls::new(gtk::PackType::End);
    board_controls.set_decoration_layout(Some(WINDOW_DECORATION_LAYOUT));
    header.pack_end(&board_controls);
    let header_title = adw::WindowTitle::new("Desk for Jira", "Jira issues and boards");
    header.set_title_widget(Some(&header_title));
    let sidebar_toggle = gtk::ToggleButton::builder()
        .icon_name("sidebar-show-symbolic")
        .tooltip_text("Show or hide workspace sidebar")
        .build();
    sidebar_toggle.add_css_class("flat");
    sidebar_toggle.set_active(initial_layout.sidebar_visible);
    let connect_button = gtk::Button::builder()
        .icon_name("avatar-default-symbolic")
        .tooltip_text("Connect or switch Jira account")
        .build();
    let disconnect_button = gtk::Button::builder()
        .icon_name("system-log-out-symbolic")
        .tooltip_text("Disconnect and erase saved credentials")
        .build();
    let refresh_button = gtk::Button::builder()
        .icon_name("view-refresh-symbolic")
        .tooltip_text("Refresh Jira data")
        .build();
    let palette_button = gtk::Button::builder()
        .icon_name("system-search-symbolic")
        .tooltip_text("Command palette (Ctrl+K / Ctrl+Shift+P)")
        .build();
    palette_button.add_css_class("flat");
    let worktrees_button = gtk::Button::new();
    let worktrees_label = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    worktrees_label.append(&gtk::Image::from_icon_name("folder-symbolic"));
    worktrees_label.append(&gtk::Label::new(Some("Worktrees")));
    worktrees_button.set_child(Some(&worktrees_label));
    worktrees_button.add_css_class("flat");
    worktrees_button.add_css_class("header-worktrees-action");
    worktrees_button.set_tooltip_text(Some("Manage local Git worktrees across all repositories"));
    let activity_button = gtk::Button::from_icon_name("document-open-recent-symbolic");
    activity_button.add_css_class("flat");
    activity_button.set_tooltip_text(Some("Activity history — actions performed in Desk for Jira"));
    let pr_review_button = gtk::Button::from_icon_name("document-edit-symbolic");
    pr_review_button.add_css_class("flat");
    pr_review_button.set_tooltip_text(Some("PR Review — explore and triage a colleague’s pull request"));
    let inbox_button = gtk::Button::new();
    inbox_button.add_css_class("flat");
    inbox_button.add_css_class("sidebar-action");
    inbox_button.set_tooltip_text(Some("Recent changes by colleagues on your Jira tickets"));
    let inbox_row = gtk::Box::new(gtk::Orientation::Horizontal, 9);
    inbox_row.append(&gtk::Image::from_icon_name("mail-unread-symbolic"));
    let inbox_title = gtk::Label::new(Some("Activity Inbox"));
    inbox_title.set_xalign(0.0);
    inbox_title.set_hexpand(true);
    inbox_row.append(&inbox_title);
    let inbox_count = gtk::Label::new(None);
    inbox_count.add_css_class("pinned-count");
    inbox_count.set_visible(false);
    inbox_row.append(&inbox_count);
    inbox_button.set_child(Some(&inbox_row));
    let spinner = gtk::Spinner::new();
    spinner.set_visible(false);
    header.pack_start(&sidebar_toggle);
    header.pack_end(&disconnect_button);
    header.pack_end(&refresh_button);
    header.pack_end(&palette_button);
    header.pack_end(&worktrees_button);
    header.pack_end(&activity_button);
    header.pack_end(&pr_review_button);
    header.pack_end(&spinner);


    let center = gtk::Box::new(gtk::Orientation::Vertical, 10);
    center.set_margin_top(16);
    center.set_margin_start(16);
    center.set_margin_end(16);
    center.set_margin_bottom(12);
    center.set_hexpand(true);
    center.set_width_request(300);

    let heading = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    heading.add_css_class("board-heading");
    let board_mark = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    board_mark.add_css_class("board-mark");
    board_mark.append(&gtk::Image::from_icon_name("view-grid-symbolic"));
    heading.append(&board_mark);
    let heading_text = gtk::Box::new(gtk::Orientation::Vertical, 3);
    heading_text.set_hexpand(true);
    let center_title = gtk::Label::new(Some("Unified board"));
    center_title.add_css_class("title-2");
    center_title.add_css_class("board-title");
    center_title.set_xalign(0.0);
    heading_text.append(&center_title);
    let projects_label = gtk::Label::new(Some("No projects selected"));
    projects_label.add_css_class("board-subtitle");
    projects_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    projects_label.set_xalign(0.0);
    heading_text.append(&projects_label);
    heading.append(&heading_text);
    center.append(&heading);

    let manage_projects_button = gtk::Button::with_label("Choose projects…");
    manage_projects_button.add_css_class("flat");
    manage_projects_button.add_css_class("sidebar-action");
    manage_projects_button.set_tooltip_text(Some("Choose the projects included in this board"));
    manage_projects_button.set_sensitive(false);
    let manage_columns_button = gtk::Button::with_label("Edit columns");
    manage_columns_button.add_css_class("sidebar-action");
    manage_columns_button.set_sensitive(false);
    manage_columns_button.set_tooltip_text(Some("Edit status columns and their order"));
    let manage_worktree_visibility_button = gtk::Button::with_label("Worktree visibility…");
    manage_worktree_visibility_button.add_css_class("sidebar-action");
    manage_worktree_visibility_button.add_css_class("flat");
    manage_worktree_visibility_button.set_tooltip_text(Some("Choose which Jira statuses show the Git worktree panel"));
    manage_worktree_visibility_button.set_sensitive(false);

    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Search issues… (/)"));
    search.set_width_request(190);
    search.set_hexpand(false);
    let mine_filter = scope_button("Mine", &gtk::Image::from_icon_name("avatar-default-symbolic"));
    let unassigned_filter = scope_button("Unassigned", &unassigned_scope_icon());
    let all_filter = scope_button("All", &gtk::Image::from_icon_name("system-users-symbolic"));
    unassigned_filter.set_group(Some(&mine_filter));
    all_filter.set_group(Some(&mine_filter));
    mine_filter.set_active(true);
    let filters = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    filters.add_css_class("linked");
    for button in [&mine_filter, &unassigned_filter, &all_filter] {
        filters.append(button);
    }
    let sprint_filter = gtk::CheckButton::with_label("Active sprint only");
    sprint_filter.set_tooltip_text(Some("Show only issues in an active sprint"));
    // Filters and search share a single, compact toolbar.
    let filters_row = gtk::Box::new(gtk::Orientation::Horizontal, 9);
    filters_row.add_css_class("board-toolbar");
    filters.add_css_class("scope-filters");
    filters_row.append(&filters);
    filters_row.append(&sprint_filter);
    let status = gtk::Label::new(Some("Connecting to keyring…"));
    status.add_css_class("dim-label");
    status.set_hexpand(true);
    status.set_halign(gtk::Align::End);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    filters_row.append(&status);
    filters_row.append(&search);
    center.append(&filters_row);

    // Never take up board space when the user has no pinned issues.
    let pinned_section = gtk::Box::new(gtk::Orientation::Vertical, 6);
    pinned_section.add_css_class("pinned-strip");
    pinned_section.set_visible(false);
    let pinned_heading = gtk::Box::new(gtk::Orientation::Horizontal, 7);
    pinned_heading.add_css_class("pinned-heading");
    pinned_heading.append(&gtk::Image::from_icon_name("view-pin-symbolic"));
    let pinned_title = gtk::Label::new(Some("Pinned"));
    pinned_title.add_css_class("pinned-title");
    pinned_title.set_xalign(0.0);
    pinned_heading.append(&pinned_title);
    let pinned_count = gtk::Label::new(None);
    pinned_count.add_css_class("pinned-count");
    pinned_count.set_visible(false);
    pinned_heading.append(&pinned_count);
    pinned_section.append(&pinned_heading);
    let pinned_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    pinned_box.set_halign(gtk::Align::Start);
    pinned_box.set_valign(gtk::Align::Center);
    let pinned_scroll = gtk::ScrolledWindow::new();
    pinned_scroll.add_css_class("pinned-scroll");
    // Avoid a permanent thick scrollbar under a single row of pinned issues.
    pinned_scroll.set_overlay_scrolling(true);
    pinned_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
    // This is a single row of short items, not a second vertically growing board.
    pinned_scroll.set_propagate_natural_height(false);
    pinned_scroll.set_min_content_height(52);
    pinned_scroll.set_vexpand(false);
    pinned_scroll.set_child(Some(&pinned_box));
    pinned_scroll.set_visible(false);
    pinned_section.append(&pinned_scroll);
    center.append(&pinned_section);

    let board_box = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    // Fill the viewport for centered empty/loading states. Individual columns
    // keep their fixed widths, so a wide window does not stretch issue cards.
    board_box.set_hexpand(true);
    board_box.set_halign(gtk::Align::Fill);
    let scroller = gtk::ScrolledWindow::new();
    scroller.add_css_class("board-scroll");
    scroller.set_min_content_width(320);
    scroller.set_propagate_natural_width(false);
    scroller.set_overlay_scrolling(false);
    scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
    scroller.set_hexpand(true);
    scroller.set_vexpand(true);
    scroller.set_child(Some(&board_box));
    center.append(&scroller);

    let detail_panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
    detail_panel.set_width_request(390);
    detail_panel.add_css_class("detail-panel");
    detail_panel.set_visible(false);
    let detail_header = adw::HeaderBar::new();
    detail_header.add_css_class("pane-header");
    detail_header.add_css_class("detail-pane-header");
    detail_header.set_show_start_title_buttons(false);
    detail_header.set_show_end_title_buttons(false);
    let detail_controls = gtk::WindowControls::new(gtk::PackType::End);
    detail_controls.set_decoration_layout(Some(WINDOW_DECORATION_LAYOUT));
    detail_controls.set_visible(false);
    detail_header.pack_end(&detail_controls);
    let detail_heading = gtk::Label::new(Some("Ticket"));
    detail_heading.add_css_class("detail-header-key");
    detail_heading.set_xalign(0.5);
    detail_header.set_title_widget(Some(&detail_heading));
    let open_in_jira = gtk::Button::from_icon_name("send-to-symbolic");
    open_in_jira.add_css_class("flat");
    open_in_jira.add_css_class("detail-header-action");
    open_in_jira.set_tooltip_text(Some("Open this issue in Jira"));
    open_in_jira.set_visible(false);
    detail_header.pack_end(&open_in_jira);
    // The inspector still offers worktree management when its main panel is hidden.
    let worktree_more = gtk::MenuButton::new();
    worktree_more.set_icon_name("view-more-symbolic");
    worktree_more.add_css_class("flat");
    worktree_more.add_css_class("detail-header-action");
    worktree_more.set_tooltip_text(Some("More issue actions"));
    worktree_more.set_visible(false);
    let worktree_popover = gtk::Popover::new();
    let worktree_actions = gtk::Box::new(gtk::Orientation::Vertical, 0);
    worktree_actions.add_css_class("board-settings-menu");
    let manage_hidden_worktree = gtk::Button::with_label("Manage worktree…");
    manage_hidden_worktree.add_css_class("flat");
    manage_hidden_worktree.add_css_class("sidebar-action");
    worktree_actions.append(&manage_hidden_worktree);
    worktree_popover.set_child(Some(&worktree_actions));
    worktree_more.set_popover(Some(&worktree_popover));
    detail_header.pack_end(&worktree_more);
    let pin_detail = gtk::Button::from_icon_name("view-pin-symbolic");
    pin_detail.add_css_class("flat");
    pin_detail.add_css_class("detail-header-action");
    pin_detail.set_tooltip_text(Some("Pin issue"));
    pin_detail.set_visible(false);
    detail_header.pack_end(&pin_detail);
    let close_detail = gtk::Button::from_icon_name("window-close-symbolic");
    close_detail.add_css_class("flat");
    close_detail.set_tooltip_text(Some("Close issue details (Esc)"));
    detail_header.pack_start(&close_detail);
    let history_nav = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    history_nav.add_css_class("linked");
    let history_back = gtk::Button::from_icon_name("go-previous-symbolic");
    history_back.add_css_class("flat");
    history_back.add_css_class("detail-header-action");
    history_back.set_tooltip_text(Some("Previous issue (Alt+Left)"));
    history_back.set_sensitive(false);
    history_nav.append(&history_back);
    let history_forward = gtk::Button::from_icon_name("go-next-symbolic");
    history_forward.add_css_class("flat");
    history_forward.add_css_class("detail-header-action");
    history_forward.set_tooltip_text(Some("Next issue (Alt+Right)"));
    history_forward.set_sensitive(false);
    history_nav.append(&history_forward);
    detail_header.pack_start(&history_nav);
    // Keep the header full-bleed; individual content sections own their padding.
    let detail_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    detail_box.set_hexpand(true);
    let detail_scroll = gtk::ScrolledWindow::new();
    detail_scroll.set_min_content_width(360);
    detail_scroll.set_propagate_natural_width(false);
    detail_scroll.set_child(Some(&detail_box));
    detail_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    detail_scroll.set_vexpand(true);
    let detail_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let detail_actions = gtk::Box::new(gtk::Orientation::Vertical, 8);
    detail_actions.add_css_class("detail-actions");
    detail_actions.set_visible(false);
    detail_content.append(&detail_scroll);
    let detail_toolbar = adw::ToolbarView::new();
    detail_toolbar.set_vexpand(true);
    detail_toolbar.add_top_bar(&detail_header);
    detail_toolbar.set_content(Some(&detail_content));
    detail_panel.append(&detail_toolbar);

    // The sidebar has its own complete surface, including a matching header.
    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 0);
    sidebar.add_css_class("workspace-sidebar");
    sidebar.set_width_request(184);
    sidebar.set_hexpand(false);
    let sidebar_content = gtk::Box::new(gtk::Orientation::Vertical, 14);
    sidebar_content.set_margin_top(10);
    sidebar_content.set_margin_bottom(16);
    sidebar_content.set_margin_start(12);
    sidebar_content.set_margin_end(12);
    let sidebar_header = adw::HeaderBar::new();
    sidebar_header.add_css_class("pane-header");
    sidebar_header.add_css_class("sidebar-pane-header");
    sidebar_header.set_show_title(false);
    sidebar_header.set_show_start_title_buttons(false);
    sidebar_header.set_show_end_title_buttons(false);
    sidebar_header.pack_end(&connect_button);
    let sidebar_toolbar = adw::ToolbarView::new();
    sidebar_toolbar.set_vexpand(true);
    sidebar_toolbar.add_top_bar(&sidebar_header);
    sidebar_toolbar.set_content(Some(&sidebar_content));
    sidebar.append(&sidebar_toolbar);
    let board_nav = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    board_nav.add_css_class("sidebar-current");
    let board_button = gtk::Button::new();
    board_button.add_css_class("flat");
    board_button.set_hexpand(true);
    let board_button_content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    board_button_content.append(&gtk::Image::from_icon_name("view-grid-symbolic"));
    let nav_label = gtk::Label::new(Some("Unified board"));
    nav_label.set_xalign(0.0);
    nav_label.set_hexpand(true);
    board_button_content.append(&nav_label);
    board_button.set_child(Some(&board_button_content));
    board_nav.append(&board_button);
    // All board-level settings live in one contextual menu next to Unified board.
    let board_menu = gtk::MenuButton::new();
    board_menu.set_icon_name("emblem-system-symbolic");
    board_menu.set_tooltip_text(Some("Configure unified board"));
    board_menu.add_css_class("flat");
    board_menu.add_css_class("board-settings-trigger");
    board_nav.append(&board_menu);
    sidebar_content.append(&board_nav);
    sidebar_content.append(&inbox_button);
    let sidebar_releases = gtk::Button::new();
    sidebar_releases.add_css_class("flat");
    sidebar_releases.add_css_class("sidebar-action");
    let release_nav = gtk::Box::new(gtk::Orientation::Horizontal, 9);
    release_nav.append(&gtk::Image::from_icon_name("x-office-calendar-symbolic"));
    let release_label = gtk::Label::new(Some("Releases"));
    release_label.set_xalign(0.0);
    release_label.set_hexpand(true);
    release_nav.append(&release_label);
    sidebar_releases.set_child(Some(&release_nav));
    sidebar_releases.set_visible(false);
    sidebar_content.append(&sidebar_releases);

    let projects_heading = gtk::Label::new(Some("FILTER BY PROJECT"));
    projects_heading.add_css_class("sidebar-eyebrow");
    projects_heading.set_xalign(0.0);
    projects_heading.set_margin_top(4);
    sidebar_content.append(&projects_heading);
    let sidebar_projects = gtk::Box::new(gtk::Orientation::Vertical, 2);
    sidebar_projects.add_css_class("sidebar-projects");
    sidebar_content.append(&sidebar_projects);
    let sidebar_dashboards = gtk::Box::new(gtk::Orientation::Vertical, 2);
    sidebar_content.append(&sidebar_dashboards);

    let board_popover = gtk::Popover::new();
    let settings_actions = gtk::Box::new(gtk::Orientation::Vertical, 5);
    settings_actions.add_css_class("board-settings-menu");
    settings_actions.append(&manage_projects_button);
    settings_actions.append(&manage_columns_button);
    settings_actions.append(&manage_worktree_visibility_button);
    board_popover.set_child(Some(&settings_actions));
    board_menu.set_popover(Some(&board_popover));
    for action in [&manage_projects_button, &manage_columns_button, &manage_worktree_visibility_button] {
        let popover = board_popover.clone();
        action.connect_clicked(move |_| popover.popdown());
    }

    // A splitter gives the sidebar a draggable edge; the titlebar toggles it.
    let workspace_split = gtk::Paned::new(gtk::Orientation::Horizontal);
    workspace_split.add_css_class("workspace-root");
    workspace_split.set_position(initial_layout.sidebar_width);
    workspace_split.set_resize_start_child(false);
    workspace_split.set_resize_end_child(true);
    workspace_split.set_shrink_start_child(true);
    workspace_split.set_shrink_end_child(true);
    workspace_split.set_hexpand(true);
    workspace_split.set_start_child(Some(&sidebar));
    let saved_sidebar_width = Rc::new(Cell::new(initial_layout.sidebar_width));
    sidebar.set_visible(initial_layout.sidebar_visible);
    sidebar_toggle.connect_toggled({
        let sidebar = sidebar.clone();
        let workspace_split = workspace_split.clone();
        let saved_sidebar_width = saved_sidebar_width.clone();
        let layout = layout.clone();
        let layout_save_timer = layout_save_timer.clone();
        move |button| {
            if button.is_active() {
                sidebar.set_visible(true);
                workspace_split.set_position(saved_sidebar_width.get());
            } else {
                let width = workspace_split.position();
                if width >= 184 {
                    saved_sidebar_width.set(width);
                    layout.borrow_mut().sidebar_width = width;
                }
                sidebar.set_visible(false);
            }
            layout.borrow_mut().sidebar_visible = button.is_active();
            queue_layout_save(&layout, &layout_save_timer);
        }
    });
    workspace_split.connect_position_notify({
        let sidebar = sidebar.downgrade();
        let saved_sidebar_width = saved_sidebar_width.clone();
        let layout = layout.clone();
        let layout_save_timer = layout_save_timer.clone();
        move |paned| {
            if sidebar.upgrade().is_none_or(|sidebar| !sidebar.is_visible()) {
                return;
            }
            let width = paned.position();
            if !(184..=800).contains(&width) || paned.width() <= 0 {
                return;
            }
            saved_sidebar_width.set(width);
            let changed = layout.borrow().sidebar_width != width;
            if changed {
                layout.borrow_mut().sidebar_width = width;
                queue_layout_save(&layout, &layout_save_timer);
            }
        }
    });

    let center_toolbar = adw::ToolbarView::new();
    center_toolbar.add_top_bar(&header);
    center_toolbar.set_content(Some(&center));
    let saved_detail_width = Rc::new(Cell::new(initial_layout.detail_width));
    let restoring_detail_width = Rc::new(Cell::new(false));
    let inner_split = gtk::Paned::new(gtk::Orientation::Horizontal);
    inner_split.set_start_child(Some(&center_toolbar));
    inner_split.set_end_child(Some(&detail_panel));
    // Never let a long description or a wide board force sibling panes off-screen.
    inner_split.set_position(790);
    inner_split.set_resize_start_child(true);
    inner_split.set_resize_end_child(false);
    inner_split.set_shrink_start_child(true);
    inner_split.set_shrink_end_child(true);
    inner_split.set_hexpand(true);

    // Keep the board/issue inspector alive as the first page. PR reviews get
    // full-width pages, not another narrow dialog or inspector subpanel.
    let tabs = adw::TabView::new();
    crate::codex_ui::install_tabs(&tabs);
    tabs.set_hexpand(true);
    tabs.set_vexpand(true);
    let board_tab = tabs.append(&inner_split);
    board_tab.set_title("Board");
    {
        let tabs = tabs.clone();
        let board_tab = board_tab.clone();
        board_button.connect_clicked(move |_| tabs.set_selected_page(&board_tab));
    }
    {
        let board_nav = board_nav.downgrade();
        let board_tab = board_tab.clone();
        tabs.connect_selected_page_notify(move |tabs| {
            if let Some(board_nav) = board_nav.upgrade() {
                if tabs.selected_page().as_ref() == Some(&board_tab) {
                    board_nav.add_css_class("sidebar-current");
                } else {
                    board_nav.remove_css_class("sidebar-current");
                }
            }
        });
    }
    tabs.connect_close_page({
        let board_tab = board_tab.clone();
        move |view, page| {
            if page == &board_tab {
                view.close_page_finish(page, false);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        }
    });
    tabs.connect_page_detached(|_, page, _| {
        crate::pr_review_workspace::forget_page(page);
        crate::codex_ui::forget_page(page);
    });
    tabs.connect_selected_page_notify(|view| {
        if let Some(page) = view.selected_page() {
            page.set_needs_attention(false);
        }
    });
    let tab_bar = adw::TabBar::new();
    tab_bar.set_view(Some(&tabs));
    tab_bar.set_autohide(true);
    tab_bar.set_hexpand(true);
    let new_review = gtk::Button::from_icon_name("list-add-symbolic");
    new_review.add_css_class("flat");
    new_review.set_tooltip_text(Some("New PR review"));
    new_review.set_visible(false);
    new_review.connect_clicked({
        let tabs = tabs.clone();
        let window = window.clone();
        move |_| pr_review::show(&window, &tabs, None)
    });
    tabs.connect_notify_local(Some("n-pages"), {
        let new_review = new_review.clone();
        move |view, _| new_review.set_visible(view.n_pages() > 1)
    });
    let tab_header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    tab_header.append(&tab_bar);
    tab_header.append(&new_review);
    // When the tab strip exists, keep window controls there for every page.
    // Switching pages must not hide or recreate the window controls. With
    // only the board open, retain the split-pane header layout.
    let tab_controls = gtk::WindowControls::new(gtk::PackType::End);
    tab_controls.set_decoration_layout(Some(WINDOW_DECORATION_LAYOUT));
    tab_controls.set_valign(gtk::Align::Center);
    tab_controls.set_visible(false);
    tab_header.append(&tab_controls);
    let sync_window_controls = {
        let board_controls = board_controls.downgrade();
        let detail_controls = detail_controls.downgrade();
        let tab_controls = tab_controls.downgrade();
        let detail_panel = detail_panel.downgrade();
        let tabs = tabs.downgrade();
        move || {
            let (Some(board), Some(detail), Some(strip), Some(panel), Some(tabs)) = (
                board_controls.upgrade(), detail_controls.upgrade(), tab_controls.upgrade(),
                detail_panel.upgrade(), tabs.upgrade(),
            ) else { return };
            let (show_board, show_detail, show_strip) =
                window_controls_visibility(tabs.n_pages(), panel.is_visible());
            board.set_visible(show_board);
            detail.set_visible(show_detail);
            strip.set_visible(show_strip);
        }
    };
    tabs.connect_notify_local(Some("n-pages"), {
        let sync = sync_window_controls.clone();
        move |_, _| sync()
    });
    detail_panel.connect_notify_local(Some("visible"), {
        let sync = sync_window_controls.clone();
        move |_, _| sync()
    });
    sync_window_controls();
    let tabbed_workspace = gtk::Box::new(gtk::Orientation::Vertical, 0);
    tabbed_workspace.set_hexpand(true);
    tabbed_workspace.set_vexpand(true);
    tabbed_workspace.append(&tab_header);
    tabbed_workspace.append(&tabs);
    workspace_split.set_end_child(Some(&tabbed_workspace));
    let toast = adw::ToastOverlay::new();
    toast.set_child(Some(&workspace_split));
    window.set_content(Some(&toast));
    let activity_events = sender.clone();
    let development = development::DevelopmentPanel::new(
        &window, &toast, &worktree_more,
        Rc::new(move || { let _ = activity_events.send(Event::ActivityChanged); }),
    );
    let pull_requests = pull_requests::PullRequestsPanel::new(&tabs);

    let ui = Ui {
        window, toast, header_title, spinner, status, projects_label, sidebar_projects, sidebar_dashboards, sidebar_releases,
        project_filter: Rc::new(RefCell::new(None)),
        releases_view: Rc::new(RefCell::new(None)),
        connect_button, disconnect_button, refresh_button,
        manage_projects_button, manage_columns_button, manage_worktree_visibility_button,
        palette_button, worktrees_button, activity_button, pr_review_button,
        inbox_button, inbox_count, inbox_polling: Rc::new(Cell::new(false)),
        palette_window: Rc::new(RefCell::new(None)),
        pending_direct_issue: Rc::new(RefCell::new(None)),
        search, center_title,
        board_box, pinned_section, pinned_box, pinned_scroll, pinned_count,
        detail_box,
        local_label_chips: Rc::new(RefCell::new(chip_wrap::ChipWrap::default())),
        development, pull_requests, comments_box: Rc::new(RefCell::new(gtk::Box::new(gtk::Orientation::Vertical, 10))),
        comments_request: Rc::new(Cell::new(0)),
        children_box: Rc::new(RefCell::new(gtk::Box::new(gtk::Orientation::Vertical, 9))),
        linked_issues_box: Rc::new(RefCell::new(gtk::Box::new(gtk::Orientation::Vertical, 9))),
        children_request: Rc::new(Cell::new(0)),
        detail_actions, detail_panel, detail_heading, history_back, history_forward,
        issue_history: Rc::new(RefCell::new(IssueHistory::default())),
        open_in_jira, pin_detail, inner_split,
        tabs, board_tab,
        state: state.clone(),
        detail_request: Rc::new(Cell::new(0)),
        transition_busy: Rc::new(Cell::new(false)),
        transition_form: Rc::new(RefCell::new(None)),
        saved_detail_width, restoring_detail_width,
        layout: layout.clone(), layout_save_timer: layout_save_timer.clone(),
        mine_filter, unassigned_filter, all_filter, sprint_filter,
        restoring_view: Rc::new(Cell::new(false)),
        image_slots: Rc::new(RefCell::new(issue_detail::ImageSlots::new())),
        events: sender.clone(),
        selected_issue: Rc::new(RefCell::new(None)),
        remembered_issue: Rc::new(RefCell::new(None)),
        selected_button: Rc::new(RefCell::new(None)),
        collapsed_columns: Rc::new(RefCell::new(HashSet::new())),
    };
    {
        let ui = ui.clone();
        ui.sidebar_releases.clone().connect_clicked(move |_| {
            let (account, projects, generation) = {
                let state = ui.state.borrow();
                (state.account.clone(), release_projects(&ui, &state), state.generation)
            };
            let Some(account) = account.filter(|a| a.mode == AuthMode::Cloud) else { return; };
            let state = ui.state.clone();
            let events = ui.events.clone();
            crate::dashboard_ui::show_releases(&ui.tabs, account, projects, Rc::new(move |key| {
                if state.borrow().generation == generation {
                    let _ = events.send(Event::OpenLinkedIssue(key.to_owned()));
                }
            }), &ui.releases_view);
        });
    }
    {
        let projects = ui.sidebar_projects.downgrade();
        let projects_heading = projects_heading.downgrade();
        let releases = ui.sidebar_releases.downgrade();
        let dashboards = ui.sidebar_dashboards.downgrade();
        let board = ui.board_tab.clone();
        ui.tabs.connect_selected_page_notify(move |tabs| {
            let selected = tabs.selected_page();
            let is_board = selected.as_ref() == Some(&board);
            let name = selected.map(|page| page.child().widget_name());
            // Unified board and Releases share the same project filter.
            // Imported Jira dashboards retain their own gadget configuration.
            let show_project_filter = is_board || name.as_deref() == Some(crate::dashboard_ui::RELEASES_PAGE);
            if let Some(projects) = projects.upgrade() {
                projects.set_visible(show_project_filter);
            }
            if let Some(heading) = projects_heading.upgrade() {
                heading.set_visible(show_project_filter);
            }
            if let Some(releases) = releases.upgrade() {
                if name.as_deref() == Some(crate::dashboard_ui::RELEASES_PAGE) {
                    releases.add_css_class("workspace-selected");
                } else { releases.remove_css_class("workspace-selected"); }
            }
            if let Some(dashboards) = dashboards.upgrade() {
                update_dashboard_selection(&dashboards, name.as_deref());
            }
        });
    }
    {
        let releases_view = ui.releases_view.clone();
        ui.tabs.connect_page_detached(move |_, page, _| {
            if page.child().widget_name() == crate::dashboard_ui::RELEASES_PAGE {
                releases_view.borrow_mut().take();
            }
        });
    }
    watch_detail_resize(&ui);
    install_issue_swipe(&ui);
    install_mouse_history_buttons(&ui);
    for (button, back) in [(ui.history_back.clone(), true), (ui.history_forward.clone(), false)] {
        let ui = ui.clone();
        button.connect_clicked(move |_| navigate_issue_history(&ui, back));
    }
    {
        // The action always opens the currently selected issue, not the
        // issue whose details happened to be rendered when it was created.
        let selected_issue = ui.selected_issue.clone();
        let state = state.clone();
        ui.open_in_jira.connect_clicked(move |_| {
            let key = selected_issue.borrow().clone();
            let base_url = state.borrow().account.as_ref().map(|a| a.base_url.clone());
            if let (Some(key), Some(base_url)) = (key, base_url)
                && !base_url.is_empty()
            {
                let url = format!("{}/browse/{key}", base_url.trim_end_matches('/'));
                let _ = gtk::gio::AppInfo::launch_default_for_uri(
                    &url, None::<&gtk::gio::AppLaunchContext>
                );
            }
        });
    }
    {
        let worktree_popover = worktree_popover.clone();
        let development = ui.development.clone();
        manage_hidden_worktree.connect_clicked(move |_| {
            worktree_popover.popdown();
            development.manage_current();
        });
    }
    {
        let ui = ui.clone();
        ui.pin_detail.clone().connect_clicked(move |_| {
            let key = ui.selected_issue.borrow().clone();
            let issue = {
                let state = ui.state.borrow();
                key.as_deref().and_then(|key| {
                    state.issues.iter().chain(state.pinned_issues.iter())
                        .chain(state.recent_issues.iter())
                        .find(|issue| issue.key == key).cloned()
                })
            };
            if let Some(issue) = issue {
                toggle_pinned_issue(&ui, &issue);
            }
        });
    }
    {
        let ui = ui.clone();
        close_detail.connect_clicked(move |_| dismiss_issue_details(&ui));
    }
    {
        let search = ui.search.downgrade();
        let command_ui = ui.clone();
        let close_ui = ui.clone();
        let command_state = state.clone();
        let command_sender = sender.clone();
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if is_command_palette_shortcut(key, modifiers) {
                show_command_palette(&command_ui, &command_state, &command_sender);
                return glib::Propagation::Stop;
            }
            let on_board = close_ui.tabs.selected_page().as_ref()
                == Some(&close_ui.board_tab);
            // Handle these before TabView shortcuts, including the protected
            // Board page. All window exits go through the normal close handler.
            let ctrl_only = modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::ALT_MASK
                        | gtk::gdk::ModifierType::SHIFT_MASK
                        | gtk::gdk::ModifierType::SUPER_MASK,
                );
            let alt_only = modifiers.contains(gtk::gdk::ModifierType::ALT_MASK)
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::CONTROL_MASK
                        | gtk::gdk::ModifierType::SHIFT_MASK
                        | gtk::gdk::ModifierType::SUPER_MASK,
                );
            if (ctrl_only && key == gtk::gdk::Key::q)
                || (alt_only && key == gtk::gdk::Key::F4)
            {
                close_ui.window.close();
                return glib::Propagation::Stop;
            }
            if ctrl_only && key == gtk::gdk::Key::w {
                if on_board {
                    close_ui.window.close();
                } else if let Some(page) = close_ui.tabs.selected_page() {
                    close_ui.tabs.close_page(&page);
                }
                return glib::Propagation::Stop;
            }
            if on_board && close_ui.detail_panel.is_visible()
                && modifiers.contains(gtk::gdk::ModifierType::ALT_MASK)
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::CONTROL_MASK
                        | gtk::gdk::ModifierType::SHIFT_MASK
                        | gtk::gdk::ModifierType::SUPER_MASK,
                )
            {
                if matches!(key, gtk::gdk::Key::Left | gtk::gdk::Key::KP_Left) {
                    navigate_issue_history(&close_ui, true);
                    return glib::Propagation::Stop;
                }
                if matches!(key, gtk::gdk::Key::Right | gtk::gdk::Key::KP_Right) {
                    navigate_issue_history(&close_ui, false);
                    return glib::Propagation::Stop;
                }
            }
            let Some(search) = search.upgrade() else { return glib::Propagation::Proceed };
            if on_board && key == gtk::gdk::Key::Escape
                && close_ui.detail_panel.is_visible() && !search.has_focus() {
                dismiss_issue_details(&close_ui);
                return glib::Propagation::Stop;
            }
            if on_board && key == gtk::gdk::Key::slash
                && !search.has_focus()
                && !modifiers.intersects(gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::ALT_MASK)
            {
                search.grab_focus();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        ui.window.add_controller(keys);
    }
    ui.window.connect_close_request({
        let layout = layout.clone();
        let layout_save_timer = layout_save_timer.clone();
        let sidebar = sidebar.downgrade();
        let workspace_split = workspace_split.downgrade();
        let close_ui = ui.clone();
        let saved_detail_width = ui.saved_detail_width.clone();
        move |window| {
            crate::pr_review_workspace::begin_shutdown();
            crate::codex_ui::shutdown();
            remember_visible_detail_width(&close_ui);
            let mut settings = layout.borrow_mut();
            if window.width() >= 960 && window.height() >= 580 {
                settings.window_width = window.width();
                settings.window_height = window.height();
            }
            if let (Some(sidebar), Some(paned)) = (sidebar.upgrade(), workspace_split.upgrade())
                && sidebar.is_visible() && paned.position() >= 184
            {
                settings.sidebar_width = paned.position();
            }
            // The hidden pane's allocated width is not the user's last chosen width.
            settings.detail_width = saved_detail_width.get();
            if let Some(source) = layout_save_timer.borrow_mut().take() {
                source.remove();
            }
            if let Err(error) = preferences::save_layout(&settings) {
                eprintln!("Could not save UI layout: {error}");
            }
            glib::Propagation::Proceed
        }
    });
    zoom::install(&ui.window, layout.clone());
    update_project_label(&ui, &state);
    show_empty(&ui.board_box, "Connect to Jira", "Your unified project board will appear here.");
    wire_actions(&ui, &state, &sender);
    // Restore tabs without doing network work until the user reloads a PR.
    // Per-file decisions are restored by show_files for the exact revision.
    match crate::pr_review_state::open_review_urls() {
        Ok(urls) => {
            for url in &urls {
                pr_review::show(&ui.window, &ui.tabs, Some(url));
            }
        }
        Err(error) => eprintln!("Cannot restore PR review tabs: {error}"),
    }
    {
        let ui = ui.clone();
        glib::timeout_add_local(Duration::from_secs(120), move || {
            start_inbox_poll(&ui);
            glib::ControlFlow::Continue
        });
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let sender = sender.clone();
        glib::timeout_add_local(Duration::from_millis(90), move || {
            while let Ok(event) = receiver.try_recv() {
                handle_event(&ui, &state, &sender, event);
            }
            glib::ControlFlow::Continue
        });
    }
    thread::spawn(move || {
        let _ = sender.send(Event::Stored(secrets::load().map_err(|err| err.to_string())));
    });
    ui.window.present();
}

/// Reuse in-app issue navigation, including Jira loading for tickets that
/// are not currently cached on the board.
fn show_all_worktrees(ui: &Ui) {
    let events = ui.events.clone();
    let activity_events = ui.events.clone();
    crate::all_worktrees::show(&ui.window, &ui.toast, Rc::new(move |key| {
        let _ = events.send(Event::OpenLinkedIssue(key));
    }), ui.layout.clone(), ui.state.borrow().account.clone(),
        Rc::new(move || { let _ = activity_events.send(Event::ActivityChanged); }),
    );
}

fn show_activity_history(ui: &Ui, show_jira: bool) {
    let (site, jira_entries) = {
        let state = ui.state.borrow();
        (state.account.as_ref().map(|account| account.base_url.clone()), state.inbox.entries.clone())
    };
    let Some(site) = site else {
        ui.toast.add_toast(adw::Toast::new("Connect to Jira to view activity"));
        return;
    };
    let local_entries = match preferences::load_activity(&site) {
        Ok(entries) => entries,
        Err(error) => {
            show_error(ui, &format!("Could not load activity history: {error}"));
            return;
        }
    };
    // Keep the Activity window proportional to the main window. When resized,
    // persist the proportions, so reopening after a main-window resize still fits.
    let (activity_width, activity_height) = {
        let layout = ui.layout.borrow();
        let parent_width = ui.window.width().max(960);
        let parent_height = ui.window.height().max(580);
        (
            (parent_width * layout.activity_window_width_percent / 100).max(620),
            (parent_height * layout.activity_window_height_percent / 100).max(460),
        )
    };
    let dialog = gtk::Window::builder()
        .title("Activity")
        .transient_for(&ui.window)
        .modal(true)
        .default_width(activity_width)
        .default_height(activity_height)
        .build();
    crate::dialog::close_on_escape(&dialog);
    dialog.connect_close_request({
        let main_window = ui.window.downgrade();
        let layout = ui.layout.clone();
        move |dialog| {
            if let Some(main_window) = main_window.upgrade() {
                let parent_width = main_window.width();
                let parent_height = main_window.height();
                if parent_width > 0 && parent_height > 0 && dialog.width() > 0 && dialog.height() > 0 {
                    let updated = {
                        let mut saved = layout.borrow_mut();
                        saved.activity_window_width_percent =
                            ((dialog.width() * 100 + parent_width / 2) / parent_width).clamp(50, 100);
                        saved.activity_window_height_percent =
                            ((dialog.height() * 100 + parent_height / 2) / parent_height).clamp(50, 100);
                        saved.clone()
                    };
                    if let Err(error) = preferences::save_layout(&updated) {
                        eprintln!("Could not save Activity window size: {error}");
                    }
                }
            }
            glib::Propagation::Proceed
        }
    });
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    let stack = gtk::Stack::new();
    stack.set_vexpand(true);
    let switcher = gtk::StackSwitcher::new();
    switcher.set_stack(Some(&stack));
    content.append(&switcher);

    let remote_page = gtk::Box::new(gtk::Orientation::Vertical, 9);
    let remote_heading = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let remote_hint = gtk::Label::new(Some("Changes by colleagues on tickets assigned to you, now or previously"));
    remote_hint.set_wrap(true);
    remote_hint.set_xalign(0.0);
    remote_hint.add_css_class("dim-label");
    remote_hint.set_hexpand(true);
    remote_heading.append(&remote_hint);
    let mark_all = gtk::Button::with_label("Mark all read");
    mark_all.add_css_class("flat");
    remote_heading.append(&mark_all);
    remote_page.append(&remote_heading);
    let remote_search = gtk::SearchEntry::new();
    remote_search.set_placeholder_text(Some("Filter by ticket, author or change"));
    remote_page.append(&remote_search);
    let remote_scroll = gtk::ScrolledWindow::new();
    remote_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    remote_scroll.set_vexpand(true);
    let remote_list = gtk::Box::new(gtk::Orientation::Vertical, 3);
    let mut remote_rows = Vec::new();
    let mut unread_dots = Vec::new();
    for entry in jira_entries {
        let row = gtk::Button::new();
        row.add_css_class("flat");
        row.set_halign(gtk::Align::Fill);
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        line.set_margin_top(7);
        line.set_margin_bottom(7);
        let dot = gtk::Label::new(Some("●"));
        // Opacity retains the dot's space; hiding it would shift read rows left.
        dot.set_opacity(if entry.read { 0.0 } else { 1.0 });
        dot.add_css_class("accent");
        unread_dots.push(dot.clone());
        line.append(&dot);
        line.append(&gtk::Image::from_icon_name(if entry.priority {
            "mail-replied-symbolic"
        } else {
            "document-open-recent-symbolic"
        }));
        let labels = gtk::Box::new(gtk::Orientation::Vertical, 4);
        labels.set_hexpand(true);
        let title = gtk::Label::new(Some(&format!("{} · {}", entry.key, entry.summary)));
        title.set_xalign(0.0);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.add_css_class("heading");
        labels.append(&title);
        let action = gtk::Label::new(Some(&entry.action));
        action.set_xalign(0.0);
        action.set_wrap(true);
        labels.append(&action);
        let when = entry.created.get(..16).unwrap_or(&entry.created).replace('T', " ");
        let detail = gtk::Label::new(Some(&format!("{} · {}", entry.author, when)));
        detail.set_xalign(0.0);
        detail.add_css_class("dim-label");
        labels.append(&detail);
        line.append(&labels);
        row.set_child(Some(&line));
        let ui = ui.clone();
        let id = entry.id.clone();
        let key = entry.key.clone();
        let dialog_for_row = dialog.clone();
        row.connect_clicked(move |_| {
            let (site, feed) = {
                let mut state = ui.state.borrow_mut();
                state.inbox.read(&id);
                (state.account.as_ref().map(|account| account.base_url.clone()), state.inbox.clone())
            };
            if let Some(site) = site
                && let Err(error) = preferences::save_jira_inbox(&site, &feed)
            {
                eprintln!("Could not save inbox read state: {error}");
            }
            update_inbox_count(&ui);
            let _ = ui.events.send(Event::OpenLinkedIssue(key.clone()));
            dialog_for_row.close();
        });
        remote_rows.push((row.clone(), format!("{} {} {} {}", entry.key, entry.summary, entry.action, entry.author).to_lowercase()));
        remote_list.append(&row);
    }
    if remote_rows.is_empty() {
        let empty = gtk::Label::new(Some("No Jira activity yet. The inbox checks for updates every two minutes."));
        empty.set_wrap(true);
        empty.set_margin_top(36);
        empty.add_css_class("dim-label");
        remote_list.append(&empty);
    }
    remote_search.connect_search_changed(move |search| {
        let query = search.text().to_lowercase();
        for (row, value) in &remote_rows { row.set_visible(value.contains(query.as_str())); }
    });
    {
        let ui = ui.clone();
        mark_all.connect_clicked(move |_| {
            let (site, feed) = {
                let mut state = ui.state.borrow_mut();
                state.inbox.read_all();
                (state.account.as_ref().map(|account| account.base_url.clone()), state.inbox.clone())
            };
            if let Some(site) = site
                && let Err(error) = preferences::save_jira_inbox(&site, &feed)
            {
                eprintln!("Could not save inbox read state: {error}");
            }
            for dot in &unread_dots { dot.set_opacity(0.0); }
            update_inbox_count(&ui);
        });
    }
    remote_scroll.set_child(Some(&remote_list));
    remote_page.append(&remote_scroll);
    stack.add_titled(&remote_page, Some("jira"), "Jira activity");

    let local_page = gtk::Box::new(gtk::Orientation::Vertical, 9);
    let subtitle = gtk::Label::new(Some("Actions performed in Desk for Jira, newest first"));
    subtitle.set_xalign(0.0);
    subtitle.add_css_class("dim-label");
    local_page.append(&subtitle);
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Filter by ticket or action"));
    local_page.append(&search);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 3);
    let mut searchable = Vec::new();
    for entry in local_entries {
        let row = gtk::Button::new();
        row.add_css_class("flat");
        row.set_halign(gtk::Align::Fill);
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        line.set_margin_top(7);
        line.set_margin_bottom(7);
        line.append(&gtk::Image::from_icon_name("document-open-recent-symbolic"));
        let labels = gtk::Box::new(gtk::Orientation::Vertical, 4);
        labels.set_hexpand(true);
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 9);
        let ticket = gtk::Label::new(Some(&entry.key));
        ticket.add_css_class("heading");
        heading.append(&ticket);
        let action = gtk::Label::new(Some(&entry.action));
        action.set_xalign(0.0);
        action.set_wrap(true);
        heading.append(&action);
        labels.append(&heading);
        let when = glib::DateTime::from_unix_local(entry.timestamp)
            .ok().and_then(|date| date.format("%d %b %Y, %H:%M").ok())
            .map(|date| date.to_string()).unwrap_or_default();
        let time = gtk::Label::new(Some(&when));
        time.set_xalign(0.0);
        time.add_css_class("dim-label");
        labels.append(&time);
        line.append(&labels);
        row.set_child(Some(&line));
        let key = entry.key.clone();
        let dialog_for_row = dialog.clone();
        let events = ui.events.clone();
        row.connect_clicked(move |_| {
            let _ = events.send(Event::OpenLinkedIssue(key.clone()));
            dialog_for_row.close();
        });
        searchable.push((row.clone(), format!("{} {}", entry.key, entry.action).to_lowercase()));
        list.append(&row);
    }
    if searchable.is_empty() {
        let empty = gtk::Label::new(Some("No local activity yet. Status changes and worktree actions will appear here."));
        empty.set_wrap(true);
        empty.set_margin_top(36);
        empty.add_css_class("dim-label");
        list.append(&empty);
    }
    search.connect_search_changed(move |search| {
        let query = search.text().to_lowercase();
        for (row, value) in &searchable { row.set_visible(value.contains(query.as_str())); }
    });
    scroll.set_child(Some(&list));
    local_page.append(&scroll);
    stack.add_titled(&local_page, Some("mine"), "My activity");
    stack.set_visible_child_name(if show_jira { "jira" } else { "mine" });
    content.append(&stack);
    dialog.set_child(Some(&content));
    dialog.present();
}

fn is_command_palette_shortcut(key: gtk::gdk::Key, modifiers: gtk::gdk::ModifierType) -> bool {
    use gtk::gdk::{Key, ModifierType};

    if !modifiers.contains(ModifierType::CONTROL_MASK)
        || modifiers.intersects(ModifierType::ALT_MASK | ModifierType::SUPER_MASK)
    {
        return false;
    }

    if modifiers.contains(ModifierType::SHIFT_MASK) {
        matches!(key, Key::p | Key::P)
    } else {
        matches!(key, Key::k | Key::K)
    }
}

fn wire_actions(ui: &Ui, state: &Rc<RefCell<State>>, sender: &Sender<Event>) {
    {
        let ui = ui.clone();
        ui.pr_review_button.clone().connect_clicked(move |_| {
            pr_review::show(&ui.window, &ui.tabs, None);
        });
    }
    {
        let ui = ui.clone();
        ui.activity_button.clone().connect_clicked(move |_| show_activity_history(&ui, false));
    }
    {
        let ui = ui.clone();
        ui.inbox_button.clone().connect_clicked(move |_| show_activity_history(&ui, true));
    }
    {
        let ui = ui.clone();
        ui.worktrees_button.clone().connect_clicked(move |_| {
            show_all_worktrees(&ui);
        });
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let sender = sender.clone();
        ui.palette_button.clone().connect_clicked(move |_| {
            show_command_palette(&ui, &state, &sender);
        });
    }
    for (button, scope) in [
        (ui.mine_filter.clone(), IssueScope::Mine),
        (ui.unassigned_filter.clone(), IssueScope::Unassigned),
        (ui.all_filter.clone(), IssueScope::All),
    ] {
        let ui = ui.clone();
        let state = state.clone();
        let sender = sender.clone();
        button.connect_toggled(move |button| {
            if !button.is_active() || ui.restoring_view.get() { return; }
            let changed = {
                let mut s = state.borrow_mut();
                if s.issue_scope == scope { false } else {
                    s.issue_scope = scope;
                    true
                }
            };
            if changed {
                save_view(&ui, &state.borrow());
                start_board_load(&ui, &state, &sender);
            }
        });
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let sender = sender.clone();
        let button = ui.sprint_filter.clone();
        button.connect_toggled(move |button| {
            if ui.restoring_view.get() { return; }
            let active = button.is_active();
            let changed = {
                let mut s = state.borrow_mut();
                if s.active_sprint_only == active { false } else {
                    s.active_sprint_only = active;
                    true
                }
            };
            if changed {
                save_view(&ui, &state.borrow());
                start_board_load(&ui, &state, &sender);
            }
        });
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let sender = sender.clone();
        let button = ui.manage_projects_button.clone();
        button.connect_clicked(move |_| show_project_picker(&ui, &state, &sender));
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let button = ui.manage_columns_button.clone();
        button.connect_clicked(move |_| show_column_editor(&ui, &state));
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let button = ui.manage_worktree_visibility_button.clone();
        button.connect_clicked(move |_| show_worktree_visibility_editor(&ui, &state));
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let sender = sender.clone();
        let button = ui.connect_button.clone();
        button.connect_clicked(move |_| show_login(&ui, &state, &sender));
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let sender = sender.clone();
        let button = ui.refresh_button.clone();
        button.connect_clicked(move |_| {
            let account = { state.borrow().account.clone() };
            if let Some(account) = account {
                start_refresh(&ui, &state, &sender, account, false);
            } else {
                show_login(&ui, &state, &sender);
            }
        });
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let button = ui.search.clone();
        button.connect_search_changed(move |_| {
            if ui.restoring_view.get() { return; }
            save_view(&ui, &state.borrow());
            render_board(&ui, &state.borrow());
        });
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let sender = sender.clone();
        let button = ui.disconnect_button.clone();
        button.connect_clicked(move |_| {
            let id = {
                let mut s = state.borrow_mut();
                s.generation += 1;
                s.account = None;
                s.clear_board_cache();
                s.projects.clear();
                s.issues.clear();
                s.pinned_issues.clear();
                s.recent_issues.clear();
                s.inbox = jira_inbox::Feed::default();
                s.statuses.clear();
                s.settings = BoardSettings::default();
                s.issue_scope = IssueScope::Mine;
                s.active_sprint_only = false;
                s.generation
            };
            crate::dashboard_ui::close(&ui.tabs);
            clear_box(&ui.sidebar_dashboards);
            ui.sidebar_releases.set_visible(false);
            ui.restoring_view.set(true);
            set_busy(&ui, &state, false);
            ui.transition_busy.set(false);
            ui.header_title.set_subtitle("Not connected");
            ui.inbox_polling.set(false);
            update_inbox_count(&ui);
            ui.status.set_text("Disconnected");
            ui.projects_label.set_text("Choose projects to begin");
            clear_box(&ui.sidebar_projects);
            *ui.project_filter.borrow_mut() = None;
            ui.collapsed_columns.borrow_mut().clear();
            ui.search.set_text("");
            ui.manage_projects_button.set_sensitive(false);
            ui.manage_columns_button.set_sensitive(false);
            ui.manage_worktree_visibility_button.set_sensitive(false);
            ui.center_title.set_text("Unified board");
            ui.mine_filter.set_active(true);
            ui.sprint_filter.set_active(false);
            ui.restoring_view.set(false);
            ui.pinned_section.set_visible(false);
            clear_issue_history(&ui);
            show_empty(&ui.board_box, "Not connected", "Connect to Jira to view issues.");
            close_issue_details(&ui);
            let sender = sender.clone();
            thread::spawn(move || {
                let _ = sender.send(Event::Disconnected(id, secrets::delete().map_err(|e| e.to_string())));
            });
        });
    }
}

fn update_inbox_count(ui: &Ui) {
    let unread = ui.state.borrow().inbox.unread();
    ui.inbox_count.set_label(&unread.to_string());
    ui.inbox_count.set_visible(unread > 0);
}

fn start_inbox_poll(ui: &Ui) {
    let (account, generation, minutes) = {
        let s = ui.state.borrow();
        let Some(account) = s.account.clone() else { return; };
        (account, s.generation, jira_inbox::lookback_minutes(&s.inbox))
    };
    if ui.inbox_polling.replace(true) { return; }
    let watched: Vec<String> = preferences::load_activity(&account.base_url)
        .unwrap_or_default().into_iter().map(|entry| entry.key)
        .collect::<HashSet<_>>().into_iter().collect();
    let events = ui.events.clone();
    thread::spawn(move || {
        let result = jira_inbox::fetch(account, minutes, &watched)
            .map_err(|error| error.to_string());
        let _ = events.send(Event::InboxFetched(generation, result));
    });
}

fn transition_submit(
    ui: &Ui,
    state: &Rc<RefCell<State>>,
    sender: &Sender<Event>,
    selected_key: &str,
) -> transition_ui::TransitionSubmit {
    let selected_issue = ui.selected_issue.clone();
    let transition_busy = ui.transition_busy.clone();
    let detail_actions = ui.detail_actions.downgrade();
    let state = state.clone();
    let sender = sender.clone();
    let selected_key = selected_key.to_owned();
    Rc::new(move |transition, fields, issue_edits, worklog| {
        if transition_busy.get()
            || selected_issue.borrow().as_deref() != Some(selected_key.as_str())
        {
            return false;
        }
        let Some(account) = state.borrow().account.clone() else { return false };
        let id = state.borrow().generation;
        transition_busy.set(true);
        if let Some(actions) = detail_actions.upgrade() {
            actions.set_sensitive(false);
        }
        let key = selected_key.clone();
        let sender = sender.clone();
        thread::spawn(move || {
            let mut worklog_recorded = false;
            let mut issue_fields_saved = false;
            let result = (|| -> anyhow::Result<()> {
                let client = JiraClient::new(account)?;
                if !issue_edits.is_empty() {
                    client.edit_issue_fields(&key, issue_edits)?;
                    issue_fields_saved = true;
                }
                if let Some(log) = worklog {
                    client.add_worklog(&key, log)?;
                    worklog_recorded = true;
                }
                client.transition_issue(&key, &transition.id, fields)
            })().map_err(|error| {
                let note = match (issue_fields_saved, worklog_recorded) {
                    (true, true) => "Issue fields and work were saved, but the status did not change. ",
                    (true, false) => "Issue fields were saved, but the status did not change. ",
                    (false, true) => "Work was logged, but the status did not change. ",
                    (false, false) => "",
                };
                let jira = error.downcast_ref::<JiraTransitionError>();
                TransitionFailure {
                    message: format!("{note}{error}"),
                    worklog_recorded,
                    validation_failed: jira.is_some_and(JiraTransitionError::is_validation_failure),
                    field_keys: jira.map(|failure| failure.field_keys.clone()).unwrap_or_default(),
                }
            });
            let _ = sender.send(Event::TransitionFinished(id, key, transition, result));
        });
        true
    })
}

fn transition_form_opened(ui: &Ui) -> transition_ui::FormOpened {
    let form_slot = ui.transition_form.clone();
    Rc::new(move |form| {
        let previous = form_slot.borrow_mut().take();
        if let Some(previous) = previous {
            previous.close();
        }
        let weak_slot = Rc::downgrade(&form_slot);
        form.window.connect_close_request(move |window| {
            if let Some(slot) = weak_slot.upgrade() {
                let is_current = slot.borrow().as_ref()
                    .is_some_and(|current| current.window == *window);
                if is_current {
                    slot.borrow_mut().take();
                }
            }
            glib::Propagation::Proceed
        });
        *form_slot.borrow_mut() = Some(form);
    })
}

fn transition_error_needs_input(error: &TransitionFailure, transition: &IssueTransition) -> bool {
    // HTTP status and available Jira field metadata are structured data.
    // Never infer API semantics by parsing a localized error sentence.
    error.validation_failed
        && (!transition.fields.is_empty() || !transition.edit_fields.is_empty())
}

fn handle_event(ui: &Ui, state: &Rc<RefCell<State>>, sender: &Sender<Event>, event: Event) {
    match event {
        Event::Stored(Ok(Some(account))) => start_refresh(ui, state, sender, account, false),
        Event::Stored(Ok(None)) => {
            ui.status.set_text("No saved Jira account");
            show_login(ui, state, sender);
        }
        Event::Stored(Err(error)) => {
            show_error(ui, &error);
            ui.status.set_text("Unable to read keyring");
            show_login(ui, state, sender);
        }
        Event::Loaded(id, account, result) => {
            if state.borrow().generation != id { return; }
            set_busy(ui, state, false);
            match result {
                Ok(loaded) => {
                    let settings = preferences::load(&account.base_url).unwrap_or_else(|err| {
                        show_error(ui, &format!("Could not read board settings: {err}"));
                        BoardSettings::default()
                    });
                    let view = preferences::load_view(&account.base_url).unwrap_or_else(|err| {
                        show_error(ui, &format!("Could not read saved view: {err}"));
                        ViewSettings::default()
                    });
                    let worktree_visibility = preferences::load_worktree_visibility(&account.base_url)
                        .unwrap_or_else(|err| {
                            show_error(ui, &format!("Could not read worktree visibility: {err}"));
                            preferences::WorktreeVisibility::default()
                        });
                    let primary_transitions = preferences::load_primary_transitions(&account.base_url)
                        .unwrap_or_else(|err| {
                            show_error(ui, &format!("Could not read preferred transitions: {err}"));
                            preferences::PrimaryTransitions::default()
                        });
                    let inbox = preferences::load_jira_inbox(&account.base_url).unwrap_or_else(|error| {
                        eprintln!("Could not load Jira activity inbox: {error}");
                        jira_inbox::Feed::default()
                    });
                    let project_error = loaded.projects.as_ref().err().cloned();
                    ui.restoring_view.set(true);
                    {
                        let mut s = state.borrow_mut();
                        s.account = Some(account);
                        s.projects = loaded.projects.unwrap_or_default();
                        s.settings = settings;
                        s.worktree_visibility = worktree_visibility;
                        s.primary_transitions = primary_transitions;
                        s.statuses.clear();
                        s.issues.clear();
                        s.pinned_issues.clear();
                        s.recent_issues.clear();
                        s.inbox = inbox;
                        s.clear_board_cache();
                        s.issue_scope = view.scope;
                        s.active_sprint_only = view.active_sprint_only;
                    }
                    *ui.remembered_issue.borrow_mut() = view.open_issue;
                    *ui.project_filter.borrow_mut() = view.project_filter;
                    *ui.collapsed_columns.borrow_mut() = view.collapsed_columns;
                    ui.search.set_text(&view.search);
                    match view.scope {
                        IssueScope::Mine => ui.mine_filter.set_active(true),
                        IssueScope::Unassigned => ui.unassigned_filter.set_active(true),
                        IssueScope::All => ui.all_filter.set_active(true),
                    }
                    ui.sprint_filter.set_active(view.active_sprint_only);
                    ui.pinned_section.set_visible(false);
                    ui.manage_projects_button.set_sensitive(true);
                    ui.manage_columns_button.set_sensitive(false);
                    ui.manage_worktree_visibility_button.set_sensitive(false);
                    ui.header_title.set_subtitle(&loaded.user);
                    update_project_label(ui, state);
                    render_dashboard_sidebar(ui);
                    update_inbox_count(ui);
                    ui.inbox_polling.set(false);
                    ui.restoring_view.set(false);
                    close_issue_details(ui);
                    clear_issue_history(ui);
                    if let Some(error) = project_error {
                        show_error(ui, &format!("Could not list projects: {error}"));
                    }
                    start_board_load(ui, state, sender);
                    start_inbox_poll(ui);
                    // A remembered ticket may be outside the current board, sprint,
                    // assignee scope or search. Load it directly from Jira.
                    if let Some(key) = ui.remembered_issue.borrow().clone() {
                        let account = state.borrow().account.clone();
                        if let Some(account) = account {
                            let sender = sender.clone();
                            thread::spawn(move || {
                                let result = JiraClient::new(account)
                                    .and_then(|client| client.issues_by_keys(std::slice::from_ref(&key)))
                                    .map_err(|error| error.to_string());
                                let _ = sender.send(Event::RememberedIssueLoaded(id, key, result));
                            });
                        }
                    }
                }
                Err(error) => {
                    ui.status.set_text("Connection failed");
                    show_error(ui, &error);
                }
            }
        }
        Event::BoardLoaded(id, key, result) => {
            // Cache all completed requests, even when the user switched filters
            // while Jira was responding. Only render the currently selected one.
            if state.borrow().generation != id { return; }
            state.borrow_mut().loading_boards.remove(&key);
            match result {
                Ok(data) => {
                    let active = {
                        let mut s = state.borrow_mut();
                        s.cache_board(key.clone(), &data);
                        s.board_key() == key
                    };
                    if !active { return; }
                    set_busy(ui, state, false);
                    display_board(ui, state, data);
                }
                Err(error) => {
                    if state.borrow().board_key() != key { return; }
                    set_busy(ui, state, false);
                    show_empty(&ui.board_box, "Could not load project board", &error);
                    show_error(ui, &error);
                }
            }
        }
        Event::OpenLinkedIssue(key) => open_issue_by_key(ui, &key),
        Event::ActivityChanged => render_board(ui, &state.borrow()),
        Event::InboxFetched(id, result) => {
            if state.borrow().generation != id { return; }
            ui.inbox_polling.set(false);
            match result {
                Ok(events) => {
                    let (site, feed) = {
                        let mut s = state.borrow_mut();
                        s.inbox.merge(events);
                        (s.account.as_ref().map(|account| account.base_url.clone()), s.inbox.clone())
                    };
                    if let Some(site) = site
                        && let Err(error) = preferences::save_jira_inbox(&site, &feed)
                    {
                        eprintln!("Could not save Jira activity inbox: {error}");
                    }
                    update_inbox_count(ui);
                }
                Err(error) => eprintln!("Could not refresh Jira activity inbox: {error}"),
            }
        }
        Event::PaletteIssueLoaded(id, key, result) => {
            // A site change, another ticket selection, or closing the inspector
            // must cancel a pending direct-open result.
            if state.borrow().generation != id
                || ui.pending_direct_issue.borrow().as_deref() != Some(key.as_str())
            {
                return;
            }
            ui.pending_direct_issue.borrow_mut().take();
            match *result {
                Ok(issue) => {
                    open_issue(ui, &issue, None);
                    if !state.borrow().busy {
                        render_board(ui, &state.borrow());
                    }
                }
                Err(error) => show_error(ui, &format!("Could not open {key}: {error}")),
            }
        }
        Event::RememberedIssueLoaded(id, key, result) => {
            // Do not reopen a stale ticket when the user switched sites, opened
            // another ticket or explicitly closed the inspector while loading.
            if state.borrow().generation != id
                || ui.remembered_issue.borrow().as_deref() != Some(key.as_str())
                || ui.selected_issue.borrow().is_some()
            {
                return;
            }
            match result {
                Ok(issues) => {
                    if let Some(issue) = issues.into_iter().find(|issue| issue.key == key) {
                        open_issue(ui, &issue, None);
                        // Rebuild the card highlight only after the board has
                        // loaded; don't replace its loading indicator prematurely.
                        if !state.borrow().busy {
                            render_board(ui, &state.borrow());
                        }
                    } else {
                        eprintln!("Could not restore {key}: Jira did not return the issue");
                    }
                }
                Err(error) => eprintln!("Could not restore {key}: {error}"),
            }
        }
        Event::CommentsLoaded(id, request, key, result) => {
            if state.borrow().generation != id
                || ui.comments_request.get() != request
                || ui.selected_issue.borrow().as_deref() != Some(key.as_str())
            {
                return;
            }
            match result {
                Ok(comments) => {
                    let (attachments, base_url) = {
                        let s = state.borrow();
                        let attachments = s.issues.iter().chain(s.pinned_issues.iter())
                            .chain(s.recent_issues.iter())
                            .find(|issue| issue.key == key)
                            .map(|issue| issue.attachments.clone())
                            .unwrap_or_default();
                        let base_url = s.account.as_ref()
                            .map(|account| account.base_url.clone()).unwrap_or_default();
                        (attachments, base_url)
                    };
                    let on_issue_link = issue_link_handler(ui);
                    let slots = issue_detail::render_comments(
                        &ui.comments_box.borrow(), &comments, &attachments, &base_url, &on_issue_link,
                    );
                    let image_ids: HashSet<String> = slots.keys().cloned().collect();
                    {
                        let mut all_slots = ui.image_slots.borrow_mut();
                        for (attachment_id, targets) in slots {
                            all_slots.entry(attachment_id).or_default().extend(targets);
                        }
                    }
                    if !image_ids.is_empty()
                        && let Some(account) = state.borrow().account.clone()
                    {
                        let images = attachments.into_iter()
                            .filter(|attachment| image_ids.contains(&attachment.id))
                            .collect();
                        load_attachment_images(&ui.events, account, &key, id, images);
                    }
                }
                Err(error) => {
                    issue_detail::show_comments_error(&ui.comments_box.borrow(), &error);
                }
            }
        }
        Event::LinkedIssuesLoaded(id, request, key, result) => {
            if state.borrow().generation != id
                || ui.children_request.get() != request
                || ui.selected_issue.borrow().as_deref() != Some(key.as_str())
            {
                return;
            }
            match result {
                Ok(links) => issue_detail::render_linked_issues(
                    &ui.linked_issues_box.borrow(), &links, &issue_link_handler(ui),
                ),
                Err(error) => issue_detail::show_linked_issues_error(
                    &ui.linked_issues_box.borrow(), &error,
                ),
            }
        }
        Event::ChildrenLoaded(id, request, key, result) => {
            if state.borrow().generation != id
                || ui.children_request.get() != request
                || ui.selected_issue.borrow().as_deref() != Some(key.as_str())
            {
                return;
            }
            match result {
                Ok(children) => issue_detail::render_children(
                    &ui.children_box.borrow(), &children, &issue_link_handler(ui),
                ),
                Err(error) => issue_detail::show_children_error(
                    &ui.children_box.borrow(), &error,
                ),
            }
        }
        Event::TransitionsLoaded(id, request, key, result) => {
            if state.borrow().generation != id
                || ui.detail_request.get() != request
                || ui.selected_issue.borrow().as_deref() != Some(key.as_str())
            {
                return;
            }
            match result {
                Ok(transitions) => {
                    let Some(account) = state.borrow().account.clone() else { return };
                    let cloud = account.mode == AuthMode::Cloud;
                    let submit = transition_submit(ui, state, sender, &key);
                    let on_open = transition_form_opened(ui);
                    let context = {
                        let s = state.borrow();
                        s.recent_issues.iter().chain(s.issues.iter()).chain(s.pinned_issues.iter())
                            .find(|issue| issue.key == key && !issue.status_id.is_empty())
                            .map(|issue| (issue.project_key.clone(), issue.status_id.clone(), issue.kind.clone()))
                    };
                    let preferred = context.as_ref().and_then(|(project, status, kind)| {
                        state.borrow().primary_transitions.get(project, status, kind).map(str::to_owned)
                    });
                    let mut workflow = context.as_ref().and_then(|(project, status, kind)| {
                        resolve_workflow_context(&state.borrow().statuses, project, status, kind)
                    });
                    if let Some(workflow) = &mut workflow {
                        workflow.terminal_status_ids.extend(transitions.iter()
                            .filter(|t| t.to_category == Some(StatusCategory::Done))
                            .map(|t| t.to_id.clone()));
                    }
                    let on_primary_changed: Option<transition_ui::PrimaryChanged> =
                        context.map(|(project, status, kind)| {
                            let ui = ui.clone();
                            let state = state.clone();
                            let account = account.clone();
                            let key = key.clone();
                            Rc::new(move |id: Option<String>| {
                                {
                                    let mut s = state.borrow_mut();
                                    s.primary_transitions.set(&project, &status, &kind, id.as_deref());
                                }
                                if let Err(error) = preferences::save_primary_transitions(
                                    &account.base_url, &state.borrow().primary_transitions,
                                ) {
                                    show_error(&ui, &format!("Could not save preferred transition: {error}"));
                                }
                                request_transitions(
                                    &ui.detail_actions, &ui.detail_request, &ui.events,
                                    Some(account.clone()), state.borrow().generation, &key,
                                );
                            }) as transition_ui::PrimaryChanged
                        });
                    ui.detail_actions.set_sensitive(!ui.transition_busy.get());
                    transition_ui::render_actions(
                        &ui.detail_actions, &ui.window, &key, cloud,
                        transitions, transition_ui::ActionOptions {
                            workflow, preferred_id: preferred, on_primary_changed, submit, on_open,
                        },
                    );
                }
                Err(error) => {
                    clear_box(&ui.detail_actions);
                    let label = gtk::Label::new(Some("Unable to load workflow actions"));
                    label.set_xalign(0.0);
                    ui.detail_actions.append(&label);
                    show_error(ui, &error);
                }
            }
        }
        Event::TransitionFinished(id, key, transition, result) => {
            if state.borrow().generation != id { return; }
            ui.transition_busy.set(false);
            ui.detail_actions.set_sensitive(true);
            match result {
                Ok(()) => {
                    let completed_form = ui.transition_form.borrow_mut().take();
                    if let Some(form) = completed_form {
                        form.close();
                    }
                    let next_category = {
                        let s = state.borrow();
                        s.statuses.iter().find(|status| status.id == transition.to_id
                            && status.project_key == key.split('-').next().unwrap_or(""))
                            .and_then(|status| status.category)
                            .or(transition.to_category)
                    };
                    {
                        let mut s = state.borrow_mut();
                        let State { issues, pinned_issues, recent_issues, issue_cache, .. } = &mut *s;
                        for issue in issues.iter_mut()
                            .chain(pinned_issues.iter_mut())
                            .chain(recent_issues.iter_mut())
                            .chain(issue_cache.values_mut().flat_map(|items| items.iter_mut()))
                        {
                            if issue.key == key {
                                issue.status = transition.to_name.clone();
                                if !transition.to_id.is_empty() {
                                    issue.status_id = transition.to_id.clone();
                                }
                                issue.status_category = next_category;
                            }
                        }
                    }
                    ui.issue_history.borrow_mut().update_status(
                        &key, &transition.to_name, &transition.to_id, next_category,
                    );
                    if let Some(account) = state.borrow().account.as_ref()
                        && let Err(error) = preferences::record_activity(
                            &account.base_url, &key, &format!("Moved to {}", transition.to_name),
                        )
                    {
                        show_error(ui, &format!("Could not save activity history: {error}"));
                    }
                    render_board(ui, &state.borrow());
                    if ui.selected_issue.borrow().as_deref() == Some(key.as_str()) {
                        let issue = {
                            let s = state.borrow();
                            s.issues.iter().chain(s.pinned_issues.iter()).chain(s.recent_issues.iter())
                                .find(|issue| issue.key == key).cloned()
                        };
                        let account = state.borrow().account.clone();
                        if let Some(issue) = issue {
                            let base_url = account.as_ref().map(|a| a.base_url.as_str()).unwrap_or("");
                            render_issue_detail(ui, &issue, base_url);
                            refresh_current_worktree(ui);
                            if let Some(account) = account.clone() {
                                load_issue_images(&ui.events, account, &issue, id);
                            }
                        }
                        request_transitions(&ui.detail_actions, &ui.detail_request, &ui.events,
                            account.clone(), id, &key);
                        request_issue_comments(ui, account.clone(), id, &key);
                        request_issue_children(ui, account, id, &key);
                    }
                    ui.toast.add_toast(adw::Toast::new(&format!("Moved to {}", transition.to_name)));
                }
                Err(error) => {
                    if ui.selected_issue.borrow().as_deref() != Some(key.as_str()) {
                        return;
                    }
                    let has_form = ui.transition_form.borrow().as_ref()
                        .is_some_and(|form| form.key == key);
                    if has_form {
                        if let Some(form) = ui.transition_form.borrow().as_ref() {
                            form.show_error(&error.message, error.worklog_recorded, &error.field_keys);
                        }
                    } else if transition_error_needs_input(&error, &transition) {
                        if let Some(account) = state.borrow().account.as_ref() {
                            let cloud = account.mode == AuthMode::Cloud;
                            transition_ui::open_transition_form(
                                &ui.window, &key, cloud, transition,
                                transition_submit(ui, state, sender, &key),
                                transition_form_opened(ui),
                            );
                            if let Some(form) = ui.transition_form.borrow().as_ref() {
                                form.show_error(&error.message, error.worklog_recorded, &error.field_keys);
                            }
                        }
                    } else {
                        show_error(ui, &error.message);
                    }
                }
            }
        }
        Event::ImageLoaded(id, key, attachment_id, result) => {
            if state.borrow().generation != id
                || ui.selected_issue.borrow().as_deref() != Some(key.as_str())
            {
                return;
            }
            issue_detail::set_image(
                &ui.image_slots.borrow(),
                &attachment_id,
                result.as_deref().ok(),
            );
        }
        Event::Disconnected(id, result) => {
            if state.borrow().generation != id { return; }
            if let Err(error) = result { show_error(ui, &error); }
        }
    }
}

fn start_refresh(ui: &Ui, state: &Rc<RefCell<State>>, sender: &Sender<Event>, account: Credentials, save: bool) {
    crate::dashboard_ui::close(&ui.tabs);
    clear_box(&ui.sidebar_dashboards);
    ui.sidebar_releases.set_visible(false);
    ui.transition_busy.set(false);
    let id = {
        let mut s = state.borrow_mut();
        s.generation += 1;
        s.clear_board_cache();
        s.generation
    };
    set_busy(ui, state, true);
    ui.status.set_text("Loading Jira…");
    let sender = sender.clone();
    thread::spawn(move || {
        let result = (|| -> anyhow::Result<Loaded> {
            let client = JiraClient::new(account.clone())?;
            let user = client.myself()?;
            let projects = client.projects().map_err(|e| e.to_string());
            if save { secrets::save(&account)?; }
            Ok(Loaded { user, projects })
        })().map_err(|err| err.to_string());
        let _ = sender.send(Event::Loaded(id, account, result));
    });
}

/// Match the graph for the issue type, rather than merging workflows
/// sharing a status into one graph.
fn resolve_workflow_context(
    statuses: &[ProjectStatus],
    project: &str,
    status_id: &str,
    issue_type: &str,
) -> Option<transition_ui::WorkflowContext> {
    let status = statuses.iter().find(|s| s.project_key == project && s.id == status_id)?;
    let matching: Vec<_> = status.workflows.iter()
        .filter(|graph| graph.issue_types.contains(issue_type)).collect();
    let graph = match matching.as_slice() {
        [graph] => (*graph).clone(),
        [] if status.workflows.len() == 1
            && status.workflows[0].issue_types.is_empty() => status.workflows[0].clone(),
        _ => return None,
    };
    let terminal_status_ids = statuses.iter()
        .filter(|s| s.project_key == project
            && s.category == Some(StatusCategory::Done)
            && graph.status_ids.contains(&s.id))
        .map(|s| s.id.clone()).collect();
    Some(transition_ui::WorkflowContext {
        current_status_id: status_id.to_owned(), graph, terminal_status_ids,
    })
}

fn display_board(ui: &Ui, state: &Rc<RefCell<State>>, data: BoardData) {
    let BoardData { statuses, issues, pinned_issues, pinned_error } = data;
    let changed_settings = {
        let mut s = state.borrow_mut();
        s.issues = issues;
        s.statuses = statuses;
        if pinned_error.is_none() {
            s.pinned_issues = pinned_issues;
        }
        let previous = s.settings.clone();
        let statuses = s.statuses.clone();
        s.settings.reconcile(&statuses);
        (s.settings != previous).then(|| (
            s.account.as_ref().map(|a| a.base_url.clone()).unwrap_or_default(),
            s.settings.clone(),
        ))
    };
    if let Some((base_url, settings)) = changed_settings
        && let Err(error) = preferences::save(&base_url, &settings)
    {
        show_error(ui, &format!("Could not save board settings: {error}"));
    }
    let has_statuses = !state.borrow().statuses.is_empty();
    ui.manage_columns_button.set_sensitive(has_statuses);
    ui.manage_worktree_visibility_button.set_sensitive(has_statuses);
    render_board(ui, &state.borrow());
    // A direct-opened issue may precede loading the selected project's status
    // metadata. Recheck policy without rescanning Git on every filter change.
    let selected = ui.selected_issue.borrow().clone();
    let issue = {
        let s = state.borrow();
        selected.as_deref().and_then(|key| s.recent_issues.iter()
            .find(|issue| issue.key == key).cloned())
    };
    if let Some(issue) = issue {
        ui.development.refresh_if_policy_changed(should_show_worktree_panel(ui, &issue));
    }
    if let Some(error) = pinned_error {
        show_error(ui, &format!("Could not load pinned issues: {error}"));
    }
}

fn start_board_load(ui: &Ui, state: &Rc<RefCell<State>>, sender: &Sender<Event>) {
    let (id, key, account, cached, pending, cached_statuses, pinned_keys) = {
        let mut s = state.borrow_mut();
        let key = s.board_key();
        let cached = s.cached_board(&key);
        let pending = s.loading_boards.contains(&key);
        if cached.is_none() && !pending && !key.projects.is_empty() && s.account.is_some() {
            s.loading_boards.insert(key.clone());
        }
        let statuses = s.status_cache.get(&key.projects).cloned();
        (s.generation, key, s.account.clone(), cached, pending, statuses,
            s.settings.pinned_issues.clone())
    };
    update_project_label(ui, state);
    if key.projects.is_empty() {
        close_issue_details(ui);
        set_busy(ui, state, false);
        ui.status.set_text("Select one or more projects");
        ui.manage_columns_button.set_sensitive(false);
        ui.manage_worktree_visibility_button.set_sensitive(false);
        ui.pinned_section.set_visible(false);
        show_empty(&ui.board_box, "Choose projects", "Select ART, AFB or any other projects to build your board.");
        return;
    }
    let Some(account) = account else { return; };
    if let Some(data) = cached {
        // Switching back to a visited filter is instantaneous and does not
        // invalidate the selection when its issue is still visible.
        set_busy(ui, state, false);
        display_board(ui, state, data);
        return;
    }
    // A board refresh is not a request to close the selected inspector.
    ui.status.set_text("Loading project issues…");
    show_loading(&ui.board_box);
    set_busy(ui, state, true);
    if pending {
        // A request for this exact filter is already running; its response
        // will populate the cache and render if this filter is still active.
        return;
    }
    let sender = sender.clone();
    thread::spawn(move || {
        let result = (|| -> anyhow::Result<BoardData> {
            let client = JiraClient::new(account)?;
            let statuses = match cached_statuses {
                Some(statuses) => statuses,
                None => client.project_statuses(&key.projects)?,
            };
            let issues = client.project_issues(&key.projects, key.scope.jql(), key.active_sprint_only)?;
            let (pinned_issues, pinned_error) = match client.issues_by_keys(&pinned_keys) {
                Ok(issues) => (issues, None),
                Err(error) => (Vec::new(), Some(error.to_string())),
            };
            Ok(BoardData { statuses, issues, pinned_issues, pinned_error })
        })().map_err(|err| err.to_string());
        let _ = sender.send(Event::BoardLoaded(id, key, result));
    });
}

fn open_saved_dashboard(ui: &Ui, dashboard: crate::dashboards::Dashboard) {
    let (account, generation) = {
        let state = ui.state.borrow();
        (state.account.clone(), state.generation)
    };
    let Some(account) = account else { return; };
    let state = ui.state.clone();
    let events = ui.events.clone();
    crate::dashboard_ui::show(&ui.tabs, account, dashboard, Rc::new(move |key| {
        if state.borrow().generation == generation {
            let _ = events.send(Event::OpenLinkedIssue(key.to_owned()));
        }
    }));
}

fn update_dashboard_selection(sidebar: &gtk::Box, selected: Option<&str>) {
    let mut child = sidebar.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Some(button) = widget.first_child().and_then(|w| w.downcast::<gtk::Button>().ok()) {
            if selected.is_some_and(|name| button.widget_name() == name) {
                button.add_css_class("workspace-selected");
            } else { button.remove_css_class("workspace-selected"); }
        }
    }
}

fn render_dashboard_sidebar(ui: &Ui) {
    clear_box(&ui.sidebar_dashboards);
    let (account, generation) = {
        let state = ui.state.borrow();
        (state.account.clone(), state.generation)
    };
    ui.sidebar_releases.set_visible(account.as_ref().is_some_and(|a| a.mode == AuthMode::Cloud));
    let Some(account) = account.filter(|a| a.mode == AuthMode::Cloud) else { return; };
    let saved = match preferences::load_dashboards(&account.base_url) {
        Ok(saved) => saved,
        Err(error) => { show_error(ui, &format!("Could not load dashboards: {error}")); return; }
    };
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let title = gtk::Label::new(Some("DASHBOARDS"));
    title.add_css_class("sidebar-eyebrow");
    title.set_xalign(0.0);
    title.set_hexpand(true);
    let add = gtk::Button::from_icon_name("list-add-symbolic");
    add.add_css_class("flat");
    add.set_tooltip_text(Some("Add dashboard"));
    header.append(&title);
    header.append(&add);
    ui.sidebar_dashboards.append(&header);

    for dashboard in &saved {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        let button = gtk::Button::new();
        button.add_css_class("flat");
        button.add_css_class("sidebar-action");
        button.set_hexpand(true);
        button.set_tooltip_text(Some(&dashboard.name));
        button.set_widget_name(&crate::dashboard_ui::page_name(&dashboard.id));
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 7);
        content.append(&gtk::Image::from_icon_name("view-grid-symbolic"));
        let name = gtk::Label::new(Some(&dashboard.name));
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        content.append(&name);
        button.set_child(Some(&content));
        let remove = gtk::Button::from_icon_name("list-remove-symbolic");
        remove.add_css_class("flat");
        remove.set_tooltip_text(Some("Remove saved dashboard (locally only)"));
        {
            let ui = ui.clone();
            let site = account.base_url.clone();
            let id = dashboard.id.clone();
            button.connect_clicked(move |_| {
                if ui.state.borrow().generation != generation { return; }
                match preferences::load_dashboards(&site) {
                    Ok(saved) => if let Some(dashboard) = saved.into_iter().find(|d| d.id == id) {
                        open_saved_dashboard(&ui, dashboard);
                    },
                    Err(error) => show_error(&ui, &error.to_string()),
                }
            });
        }
        {
            let ui = ui.clone();
            let site = account.base_url.clone();
            let id = dashboard.id.clone();
            remove.connect_clicked(move |_| {
                if ui.state.borrow().generation != generation { return; }
                let result = preferences::load_dashboards(&site).and_then(|mut saved| {
                    saved.retain(|d| d.id != id);
                    preferences::save_dashboards(&site, &saved)
                });
                match result {
                    Ok(()) => {
                        crate::dashboard_ui::close_one(&ui.tabs, &id);
                        render_dashboard_sidebar(&ui);
                    }
                    Err(error) => show_error(&ui, &error.to_string()),
                }
            });
        }
        row.append(&button);
        row.append(&remove);
        ui.sidebar_dashboards.append(&row);
    }
    let selected = ui.tabs.selected_page().map(|page| page.child().widget_name());
    update_dashboard_selection(&ui.sidebar_dashboards, selected.as_deref());
    {
        let ui = ui.clone();
        add.connect_clicked(move |_| {
            if ui.state.borrow().generation != generation { return; }
            let site = account.base_url.clone();
            let saved = match preferences::load_dashboards(&site) {
                Ok(saved) => saved,
                Err(error) => { show_error(&ui, &error.to_string()); return; }
            };
            let callback_ui = ui.clone();
            crate::dashboard_ui::add_dialog(&ui.window, account.clone(), saved, Rc::new(move |dashboard| {
                if callback_ui.state.borrow().generation != generation { return false; }
                let result = preferences::load_dashboards(&site).and_then(|mut saved| {
                    if let Some(existing) = saved.iter().find(|d| d.id == dashboard.id) {
                        return Ok(existing.clone());
                    }
                    saved.push(dashboard.clone());
                    preferences::save_dashboards(&site, &saved)?;
                    Ok(dashboard)
                });
                match result {
                    Ok(dashboard) => {
                        render_dashboard_sidebar(&callback_ui);
                        open_saved_dashboard(&callback_ui, dashboard);
                        true
                    }
                    Err(error) => {
                        show_error(&callback_ui, &error.to_string());
                        false
                    }
                }
            }));
        });
    }
}

fn release_projects(ui: &Ui, state: &State) -> Vec<String> {
    let filter = ui.project_filter.borrow();
    state.settings.projects.iter()
        .filter(|key| filter.as_ref().is_none_or(|selected| selected == *key))
        .cloned().collect()
}

fn update_releases_filter(ui: &Ui, state: &State) {
    if let Some(view) = ui.releases_view.borrow().as_ref() {
        view.set_projects(release_projects(ui, state));
    }
}

fn update_project_label(ui: &Ui, state: &Rc<RefCell<State>>) {
    let projects = state.borrow().settings.projects.clone();
    clear_box(&ui.sidebar_projects);
    ui.center_title.set_text("Unified board");

    // The local project filter survives server-side scope and sprint changes.
    let invalid_project_filter = ui.project_filter.borrow().as_ref()
        .is_some_and(|project| !projects.contains(project));
    if invalid_project_filter {
        *ui.project_filter.borrow_mut() = None;
        if !ui.restoring_view.get() {
            save_view(ui, &state.borrow());
        }
    }
    update_releases_filter(ui, &state.borrow());
    if projects.is_empty() {
        ui.projects_label.set_text("Choose projects to get started");
        let label = gtk::Label::new(Some("No projects yet"));
        label.add_css_class("dim-label");
        label.set_xalign(0.0);
        ui.sidebar_projects.append(&label);
        return;
    }

    let selected = ui.project_filter.borrow().clone();
    let all_button = gtk::ToggleButton::new();
    all_button.add_css_class("sidebar-project-filter");
    all_button.set_tooltip_text(Some("Show issues from all selected projects"));
    let all_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let all_label = gtk::Label::new(Some("All projects"));
    all_label.set_hexpand(true);
    all_label.set_xalign(0.0);
    all_row.append(&all_label);
    let all_check = gtk::Image::from_icon_name("object-select-symbolic");
    all_check.add_css_class("project-filter-check");
    all_check.set_visible(selected.is_none());
    all_row.append(&all_check);
    all_button.set_child(Some(&all_row));
    all_button.set_active(selected.is_none());
    {
        let ui = ui.clone();
        let state = state.clone();
        all_button.connect_toggled(move |button| {
            all_check.set_visible(button.is_active());
            if button.is_active() {
                *ui.project_filter.borrow_mut() = None;
                save_view(&ui, &state.borrow());
                render_board(&ui, &state.borrow());
                update_releases_filter(&ui, &state.borrow());
            }
        });
    }
    ui.sidebar_projects.append(&all_button);

    for project in projects {
        let button = gtk::ToggleButton::new();
        button.set_group(Some(&all_button));
        button.add_css_class("sidebar-project-filter");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let label = gtk::Label::new(Some(&project));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        row.append(&label);
        let check = gtk::Image::from_icon_name("object-select-symbolic");
        check.add_css_class("project-filter-check");
        check.set_visible(selected.as_deref() == Some(&project));
        row.append(&check);
        button.set_child(Some(&row));
        button.set_active(selected.as_deref() == Some(&project));
        {
            let ui = ui.clone();
            let state = state.clone();
            button.connect_toggled(move |button| {
                check.set_visible(button.is_active());
                if button.is_active() {
                    *ui.project_filter.borrow_mut() = Some(project.clone());
                    save_view(&ui, &state.borrow());
                    render_board(&ui, &state.borrow());
                    update_releases_filter(&ui, &state.borrow());
                }
            });
        }
        ui.sidebar_projects.append(&button);
    }
}

fn show_login(ui: &Ui, state: &Rc<RefCell<State>>, sender: &Sender<Event>) {
    let dialog = gtk::Window::builder()
        .title("Connect to Jira")
        .transient_for(&ui.window)
        .modal(true)
        .default_width(460)
        .resizable(false)
        .build();
    crate::dialog::close_on_escape(&dialog);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(22);
    content.set_margin_bottom(22);
    content.set_margin_start(22);
    content.set_margin_end(22);

    let mode = gtk::DropDown::from_strings(&["Jira Cloud", "Jira Server / Data Center"]);
    let site = gtk::Entry::new();
    site.set_placeholder_text(Some("https://yourcompany.atlassian.net"));
    let email = gtk::Entry::new();
    email.set_placeholder_text(Some("Your Atlassian account email"));
    let token = gtk::PasswordEntry::new();
    token.set_placeholder_text(Some("API token / personal access token"));
    token.set_show_peek_icon(true);

    if let Some(account) = state.borrow().account.as_ref() {
        mode.set_selected(if account.mode == AuthMode::Cloud { 0 } else { 1 });
        site.set_text(&account.base_url);
        email.set_text(&account.email);
        token.set_text(&account.token);
    }
    email.set_sensitive(mode.selected() == 0);
    {
        let email = email.clone();
        mode.connect_selected_notify(move |dropdown| email.set_sensitive(dropdown.selected() == 0));
    }

    content.append(&field("Jira type", &mode));
    content.append(&field("Jira base URL", &site));
    content.append(&field("Email (Cloud only)", &email));
    content.append(&field("Token", &token));

    let hint = gtk::Label::new(Some("Credentials are stored in the system keyring. HTTPS is required."));
    hint.set_wrap(true);
    hint.add_css_class("dim-label");
    content.append(&hint);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let connect = gtk::Button::with_label("Connect");
    connect.add_css_class("suggested-action");
    actions.append(&cancel);
    actions.append(&connect);
    content.append(&actions);
    dialog.set_child(Some(&content));

    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| dialog.close());
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let sender = sender.clone();
        let dialog = dialog.clone();
        connect.connect_clicked(move |_| {
            let mut account = Credentials {
                base_url: site.text().to_string(),
                mode: if mode.selected() == 0 { AuthMode::Cloud } else { AuthMode::Server },
                email: email.text().to_string(),
                token: token.text().to_string(),
            };
            match account.validate() {
                Ok(()) => {
                    dialog.close();
                    start_refresh(&ui, &state, &sender, account, true);
                }
                Err(error) => show_error(&ui, &error.to_string()),
            }
        });
    }
    dialog.present();
}

fn field<T: IsA<gtk::Widget>>(label: &str, widget: &T) -> gtk::Box {
    let group = gtk::Box::new(gtk::Orientation::Vertical, 5);
    let label = gtk::Label::new(Some(label));
    label.set_xalign(0.0);
    label.add_css_class("heading");
    group.append(&label);
    group.append(widget);
    group
}

fn show_project_picker(ui: &Ui, state: &Rc<RefCell<State>>, sender: &Sender<Event>) {
    let (projects, selected) = {
        let s = state.borrow();
        (s.projects.clone(), s.settings.projects.clone())
    };
    let dialog = gtk::Window::builder()
        .title("Choose projects")
        .transient_for(&ui.window)
        .modal(true)
        .default_width(480)
        .default_height(560)
        .build();
    crate::dialog::close_on_escape(&dialog);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);
    let intro = gtk::Label::new(Some("Select the projects to combine in your board."));
    intro.set_xalign(0.0);
    intro.set_wrap(true);
    content.append(&intro);
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Search project key or name"));
    content.append(&search);
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    list.add_css_class("boxed-list");
    let mut choices = Vec::new();
    let mut searchable = Vec::new();
    for project in projects {
        let check = gtk::CheckButton::with_label(&format!("{} · {}", project.key, project.name));
        check.set_active(selected.contains(&project.key));
        check.set_margin_start(12);
        check.set_margin_end(12);
        check.set_margin_top(10);
        check.set_margin_bottom(10);
        let row = gtk::ListBoxRow::new();
        row.set_activatable(false);
        row.set_child(Some(&check));
        list.append(&row);
        searchable.push((row, format!("{} {}", project.key, project.name).to_lowercase()));
        choices.push((project.key, check));
    }
    search.connect_search_changed(move |search| {
        let text = search.text().to_lowercase();
        for (row, key) in &searchable { row.set_visible(key.contains(&text)); }
    });
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&list));
    content.append(&scroll);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let apply = gtk::Button::with_label("Apply");
    apply.add_css_class("suggested-action");
    actions.append(&cancel);
    actions.append(&apply);
    content.append(&actions);
    dialog.set_child(Some(&content));
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| dialog.close());
    }
    {
        let dialog = dialog.clone();
        let ui = ui.clone();
        let state = state.clone();
        let sender = sender.clone();
        apply.connect_clicked(move |_| {
            let selected: Vec<String> = choices.iter()
                .filter(|(_, check)| check.is_active())
                .map(|(key, _)| key.clone()).collect();
            if selected != state.borrow().settings.projects {
                state.borrow_mut().settings.projects = selected;
                save_settings(&ui, &state);
                start_board_load(&ui, &state, &sender);
            }
            dialog.close();
        });
    }
    dialog.present();
    search.grab_focus();
}

// The selector and movement buttons live outside the scrolling column list.
 // A selected status reference identifies its column across reorders.
#[derive(Clone)]
struct ColumnOrderControls {
    selected: Rc<RefCell<Option<preferences::StatusRef>>>,
    updating: Rc<Cell<bool>>,
    selector: gtk::DropDown,
    left: gtk::Button,
    right: gtk::Button,
    scroll: gtk::ScrolledWindow,
}

fn visible_column_indices(settings: &BoardSettings) -> Vec<usize> {
    settings.columns.iter().enumerate()
        .filter(|(_, column)| column.statuses.iter()
            .any(|status| settings.projects.contains(&status.project_key)))
        .map(|(index, _)| index)
        .collect()
}

fn update_column_order_controls(controls: &ColumnOrderControls, state: &Rc<RefCell<State>>) {
    let s = state.borrow();
    let visible = visible_column_indices(&s.settings);
    let selection = controls.selected.borrow().clone();
    let position = selection.as_ref()
        .and_then(|selected| visible.iter().position(|&index|
            s.settings.columns[index].statuses.contains(selected)));
    let position = position.or_else(|| (!visible.is_empty()).then_some(0));
    *controls.selected.borrow_mut() = position
        .and_then(|i| s.settings.columns[visible[i]].statuses.first().cloned());

    let labels: Vec<String> = visible.iter().enumerate()
        .map(|(i, &index)| format!(
            "{}. {}", i + 1,
            column_label(&s.settings.columns[index], &s.settings.columns, &s.settings.projects)
        ))
        .collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let model = gtk::StringList::new(&label_refs);
    controls.updating.set(true);
    controls.selector.set_model(Some(&model));
    controls.selector.set_selected(position.map(|i| i as u32).unwrap_or(gtk::INVALID_LIST_POSITION));
    controls.updating.set(false);
    controls.left.set_sensitive(position.is_some_and(|i| i > 0));
    controls.right.set_sensitive(position.is_some_and(|i| i + 1 < visible.len()));
}

fn scroll_to_selected_column(rows: &gtk::Box, controls: &ColumnOrderControls, state: &Rc<RefCell<State>>) {
    let position = {
        let s = state.borrow();
        let visible = visible_column_indices(&s.settings);
        let selected = controls.selected.borrow();
        selected.as_ref().and_then(|reference| visible.iter()
            .position(|&index| s.settings.columns[index].statuses.contains(reference)))
    };
    let Some(position) = position else { return; };
    let rows = rows.clone();
    let scroll = controls.scroll.clone();
    glib::idle_add_local_once(move || {
        let mut card = rows.first_child();
        for _ in 0..position {
            card = card.and_then(|child| child.next_sibling());
        }
        let Some(card) = card else { return; };
        let Some(bounds) = card.compute_bounds(&rows) else { return; };
        let adjustment = scroll.vadjustment();
        let top = adjustment.value();
        let bottom = top + adjustment.page_size();
        let card_top = f64::from(bounds.y());
        let card_bottom = card_top + f64::from(bounds.height());

        if card_top < top + 12.0 {
            adjustment.set_value((card_top - 12.0).max(0.0));
        } else if card_bottom > bottom - 12.0 {
            adjustment.set_value((card_bottom - adjustment.page_size() + 12.0).max(0.0));
        }
    });
}

fn move_selected_column(
    rows: &gtk::Box,
    ui: &Ui,
    state: &Rc<RefCell<State>>,
    editor: &gtk::Window,
    controls: &ColumnOrderControls,
    left: bool,
) {
    let selection = controls.selected.borrow().clone();
    let Some(selection) = selection else { return; };
    if !state.borrow_mut().settings.move_visible_column(&selection, left) {
        return;
    }
    refresh_column_editor(ui, state, rows, editor, controls);
    scroll_to_selected_column(rows, controls, state);
}


fn should_show_worktree_panel(ui: &Ui, issue: &Issue) -> bool {
    let state = ui.state.borrow();
    let category = state.statuses.iter()
        .find(|status| status.project_key == issue.project_key && status.id == issue.status_id)
        .and_then(|status| status.category)
        .or(issue.status_category);
    state.worktree_visibility.should_show(&issue.project_key, &issue.status_id, category)
}

fn refresh_current_worktree(ui: &Ui) {
    let selected = ui.selected_issue.borrow().clone();
    let (issue, account) = {
        let state = ui.state.borrow();
        let issue = selected.as_deref().and_then(|key| state.recent_issues.iter()
            .find(|issue| issue.key == key).cloned());
        (issue, state.account.clone())
    };
    if let (Some(issue), Some(account)) = (issue, account) {
        let site = account.base_url.clone();
        ui.development.set_issue_context(&issue, Some(account));
        ui.development.refresh(&site, &issue.key, &issue.summary,
            should_show_worktree_panel(ui, &issue));
    }
}

/// Configure each Jira status independently, never using its display name as a key.
fn show_worktree_visibility_editor(ui: &Ui, state: &Rc<RefCell<State>>) {
    let (projects, statuses, rules) = {
        let state = state.borrow();
        (state.settings.projects.clone(), state.statuses.clone(), state.worktree_visibility.clone())
    };
    let dialog = gtk::Window::builder()
        .title("Worktree visibility")
        .transient_for(&ui.window)
        .modal(true)
        .default_width(520)
        .default_height(640)
        .build();
    crate::dialog::close_on_escape(&dialog);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 14);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);
    let intro = gtk::Label::new(Some(
        "Show the worktree panel for these Jira statuses when no local worktree exists. \
         Existing local worktrees always remain visible."
    ));
    intro.set_wrap(true);
    intro.set_xalign(0.0);
    content.append(&intro);

    let groups = gtk::Box::new(gtk::Orientation::Vertical, 16);
    for project in projects {
        let mut project_statuses: Vec<_> = statuses.iter()
            .filter(|status| status.project_key == project)
            .collect();
        if project_statuses.is_empty() { continue; }
        project_statuses.sort_by_key(|status| status.workflow_order.unwrap_or(usize::MAX));

        let heading = gtk::Label::new(Some(&project));
        heading.add_css_class("heading");
        heading.set_xalign(0.0);
        groups.append(&heading);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        list.add_css_class("boxed-list");
        for status in project_statuses {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_margin_start(14);
            row.set_margin_end(14);
            row.set_margin_top(9);
            row.set_margin_bottom(9);
            let details = gtk::Box::new(gtk::Orientation::Vertical, 2);
            details.set_hexpand(true);
            let name = gtk::Label::new(Some(&status.name));
            name.set_xalign(0.0);
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            details.append(&name);
            let category = match status.category {
                Some(StatusCategory::Todo) => "To Do",
                Some(StatusCategory::InProgress) => "In Progress",
                Some(StatusCategory::Done) => "Done",
                None => "Uncategorized",
            };
            let description = gtk::Label::new(Some(category));
            description.set_xalign(0.0);
            description.add_css_class("dim-label");
            details.append(&description);
            row.append(&details);
            let toggle = gtk::Switch::new();
            toggle.set_valign(gtk::Align::Center);
            toggle.set_active(rules.should_show(&project, &status.id, status.category));
            toggle.set_tooltip_text(Some("Show worktree panel when no local worktree exists"));
            row.append(&toggle);
            let item = gtk::ListBoxRow::new();
            item.set_activatable(false);
            item.set_child(Some(&row));
            list.append(&item);
            let ui = ui.clone();
            let state = state.clone();
            let project = project.clone();
            let status_id = status.id.clone();
            toggle.connect_active_notify(move |toggle| {
                let (site, rules) = {
                    let mut state = state.borrow_mut();
                    state.worktree_visibility.set(&project, &status_id, toggle.is_active());
                    (state.account.as_ref().map(|account| account.base_url.clone()),
                        state.worktree_visibility.clone())
                };
                if let Some(site) = site
                    && let Err(error) = preferences::save_worktree_visibility(&site, &rules)
                {
                    show_error(&ui, &format!("Could not save worktree visibility: {error}"));
                }
                refresh_current_worktree(&ui);
            });
        }
        groups.append(&list);
    }
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    scroll.set_child(Some(&groups));
    content.append(&scroll);
    let done = gtk::Button::with_label("Done");
    done.add_css_class("suggested-action");
    done.set_halign(gtk::Align::End);
    let closing = dialog.clone();
    done.connect_clicked(move |_| closing.close());
    content.append(&done);
    dialog.set_child(Some(&content));
    dialog.present();
}

fn show_column_editor(ui: &Ui, state: &Rc<RefCell<State>>) {
    let dialog = gtk::Window::builder()
        .title("Board columns")
        .transient_for(&ui.window)
        .modal(true)
        .default_width(680)
        .default_height(720)
        .build();
    crate::dialog::close_on_escape(&dialog);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 14);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);

    let intro = gtk::Label::new(Some(
        "Each card is one board column. Select a column below and use the fixed arrows          to move it repeatedly. Add Jira statuses to combine them; Separate splits them."
    ));
    intro.set_wrap(true);
    intro.set_xalign(0.0);
    content.append(&intro);

    let rows = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_child(Some(&rows));

    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let select_label = gtk::Label::new(Some("Move column"));
    toolbar.append(&select_label);
    let selector = gtk::DropDown::from_strings(&[]);
    selector.set_hexpand(true);
    selector.set_tooltip_text(Some("Select the column to move"));
    toolbar.append(&selector);
    let left = gtk::Button::builder().icon_name("go-previous-symbolic").build();
    left.set_tooltip_text(Some("Move selected column left; click repeatedly without moving the mouse"));
    toolbar.append(&left);
    let right = gtk::Button::builder().icon_name("go-next-symbolic").build();
    right.set_tooltip_text(Some("Move selected column right; click repeatedly without moving the mouse"));
    toolbar.append(&right);
    content.append(&toolbar);
    content.append(&scroll);

    let controls = ColumnOrderControls {
        selected: Rc::new(RefCell::new(None)),
        updating: Rc::new(Cell::new(false)),
        selector: selector.clone(),
        left: left.clone(),
        right: right.clone(),
        scroll: scroll.clone(),
    };

    {
        let controls = controls.clone();
        let rows = rows.clone();
        let state = state.clone();
        selector.connect_selected_notify(move |dropdown| {
            if controls.updating.get() { return; }
            let position = dropdown.selected() as usize;
            let s = state.borrow();
            let visible = visible_column_indices(&s.settings);
            let selected = visible.get(position)
                .and_then(|&index| s.settings.columns[index].statuses.first().cloned());
            let can_move = visible.get(position).is_some();
            controls.left.set_sensitive(can_move && position > 0);
            controls.right.set_sensitive(can_move && position + 1 < visible.len());
            drop(s);
            *controls.selected.borrow_mut() = selected;
            scroll_to_selected_column(&rows, &controls, &state);
        });
    }
    {
        let controls = controls.clone();
        let ui = ui.clone();
        let state = state.clone();
        let rows = rows.clone();
        let editor = dialog.clone();
        left.connect_clicked(move |_| {
            move_selected_column(&rows, &ui, &state, &editor, &controls, true);
        });
    }
    {
        let controls = controls.clone();
        let ui = ui.clone();
        let state = state.clone();
        let rows = rows.clone();
        let editor = dialog.clone();
        right.connect_clicked(move |_| {
            move_selected_column(&rows, &ui, &state, &editor, &controls, false);
        });
    }
    rebuild_editor(&rows, ui, state, &dialog, &controls);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let reset = gtk::Button::with_label("Reset columns");
    reset.set_tooltip_text(Some("Restore columns from Jira status names"));
    actions.append(&reset);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    actions.append(&spacer);
    let done = gtk::Button::with_label("Done");
    done.add_css_class("suggested-action");
    actions.append(&done);
    content.append(&actions);
    dialog.set_child(Some(&content));
    {
        let dialog = dialog.clone();
        done.connect_clicked(move |_| dialog.close());
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let rows = rows.clone();
        let editor = dialog.clone();
        let controls = controls.clone();
        reset.connect_clicked(move |_| {
            confirm_column_reset(&ui, &state, &rows, &editor, &controls);
        });
    }
    dialog.present();
}

fn rebuild_editor(
    rows: &gtk::Box,
    ui: &Ui,
    state: &Rc<RefCell<State>>,
    editor: &gtk::Window,
    controls: &ColumnOrderControls,
) {
    clear_box(rows);
    let (columns, statuses, projects) = {
        let s = state.borrow();
        (s.settings.columns.clone(), s.statuses.clone(), s.settings.projects.clone())
    };
    let visible: Vec<usize> = columns.iter().enumerate()
        .filter(|(_, column)| column.statuses.iter().any(|s| projects.contains(&s.project_key)))
        .map(|(index, _)| index)
        .collect();

    for (position, &index) in visible.iter().enumerate() {
        let column = &columns[index];
        let matching: Vec<ProjectStatus> = column.statuses.iter()
            .filter(|reference| projects.contains(&reference.project_key))
            .filter_map(|reference| statuses.iter()
                .find(|status| status.reference() == *reference).cloned())
            .collect();
        if matching.is_empty() { continue; }

        let card = gtk::Box::new(gtk::Orientation::Vertical, 10);
        card.add_css_class("card");
        card.set_margin_bottom(4);
        card.set_margin_start(2);
        card.set_margin_end(2);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.set_margin_top(12);
        header.set_margin_start(12);
        header.set_margin_end(12);
        let heading = gtk::Label::new(Some(&format!(
            "{}. {}", position + 1, column_label(column, &columns, &projects)
        )));
        heading.set_xalign(0.0);
        heading.set_hexpand(true);
        heading.add_css_class("heading");
        heading.set_ellipsize(gtk::pango::EllipsizeMode::End);
        header.append(&heading);

        // Selecting the card only changes the selection in the persistent toolbar.
        // Moving is exclusively handled by the toolbar's fixed-position arrows.
        let choose = gtk::Button::with_label("Select");
        choose.set_tooltip_text(Some("Select this column in the fixed move toolbar"));
        header.append(&choose);
        {
            let controls = controls.clone();
            let state = state.clone();
            let reference = column.statuses[0].clone();
            choose.connect_clicked(move |_| {
                *controls.selected.borrow_mut() = Some(reference.clone());
                update_column_order_controls(&controls, &state);
            });
        }
        card.append(&header);

        let name_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        name_row.set_margin_start(12);
        name_row.set_margin_end(12);
        let name = gtk::Entry::new();
        name.set_text(&column.title);
        name.set_placeholder_text(Some("Column name"));
        name.set_tooltip_text(Some("Rename this board column without changing Jira statuses"));
        name.set_hexpand(true);
        name_row.append(&name);
        let rename = gtk::Button::with_label("Rename");
        rename.set_sensitive(false);
        name_row.append(&rename);
        card.append(&name_row);
        {
            let rename = rename.clone();
            let original = column.title.clone();
            name.connect_changed(move |entry| {
                let proposed = entry.text();
                rename.set_sensitive(!proposed.trim().is_empty() && proposed.trim() != original);
            });
        }
        {
            let rename = rename.clone();
            name.connect_activate(move |_| rename.emit_clicked());
        }
        {
            let ui = ui.clone();
            let state = state.clone();
            let rows = rows.clone();
            let editor = editor.clone();
            let anchor = column.statuses[0].clone();
            let controls = controls.clone();
            rename.connect_clicked(move |_| {
                let renamed = {
                    let mut s = state.borrow_mut();
                    let index = s.settings.columns.iter()
                        .position(|column| column.statuses.contains(&anchor));
                    index.is_some_and(|index| s.settings.rename_column(index, &name.text()))
                };
                if renamed {
                    refresh_column_editor(&ui, &state, &rows, &editor, &controls);
                }
            });
        }

        let subheading = gtk::Label::new(Some(&format!(
            "Jira statuses in this column ({})", matching.len()
        )));
        subheading.set_xalign(0.0);
        subheading.set_margin_start(12);
        subheading.set_margin_end(12);
        subheading.add_css_class("dim-label");
        card.append(&subheading);

        for status in matching {
            let status_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            status_row.set_margin_start(12);
            status_row.set_margin_end(12);
            let label = gtk::Label::new(Some(&format!("{} · {}", status.project_key, status.name)));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            label.set_tooltip_text(Some(&format!("Jira status ID: {}", status.id)));
            status_row.append(&label);

            if column.statuses.len() > 1 {
                let separate = gtk::Button::with_label("Separate");
                separate.set_tooltip_text(Some("Move this Jira status into its own new column"));
                status_row.append(&separate);
                let ui = ui.clone();
                let state = state.clone();
                let rows = rows.clone();
                let editor = editor.clone();
                let controls = controls.clone();
                separate.connect_clicked(move |_| {
                    state.borrow_mut().settings.move_status(
                        &status.reference(), None, &status.name
                    );
                    refresh_column_editor(&ui, &state, &rows, &editor, &controls);
                });
            }
            card.append(&status_row);
        }

        let add = gtk::Button::with_label("+ Add Jira status…");
        add.set_halign(gtk::Align::Start);
        add.set_margin_start(12);
        add.set_margin_bottom(12);
        add.set_tooltip_text(Some("Choose a status from another column to combine them here"));
        card.append(&add);
        {
            let ui = ui.clone();
            let state = state.clone();
            let rows = rows.clone();
            let editor = editor.clone();
            let anchor = column.statuses[0].clone();
            let controls = controls.clone();
            add.connect_clicked(move |_| {
                let target = {
                    let s = state.borrow();
                    s.settings.columns.iter()
                        .position(|column| column.statuses.contains(&anchor))
                };
                if let Some(target) = target {
                    show_add_status_picker(&ui, &state, &rows, &editor, target, &controls);
                }
            });
        }

        rows.append(&card);
    }
    if visible.is_empty() {
        let empty = gtk::Label::new(Some("No Jira statuses found for the selected projects."));
        empty.set_wrap(true);
        empty.add_css_class("dim-label");
        rows.append(&empty);
    }
    update_column_order_controls(controls, state);
}

fn show_add_status_picker(
    ui: &Ui,
    state: &Rc<RefCell<State>>,
    rows: &gtk::Box,
    editor: &gtk::Window,
    target: usize,
    controls: &ColumnOrderControls,
) {
    let (columns, mut candidates, projects) = {
        let s = state.borrow();
        let candidates = s.statuses.iter()
            .filter(|status| !s.settings.columns[target].statuses.contains(&status.reference()))
            .cloned()
            .collect::<Vec<_>>();
        (s.settings.columns.clone(), candidates, s.settings.projects.clone())
    };
    candidates.sort_by(|a, b| a.project_key.cmp(&b.project_key)
        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));

    let picker = gtk::Window::builder()
        .title("Add Jira status to column")
        .transient_for(editor)
        .modal(true)
        .default_width(540)
        .default_height(510)
        .build();
    crate::dialog::close_on_escape(&picker);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);
    let destination = column_label(&columns[target], &columns, &projects);
    let intro = gtk::Label::new(Some(&format!(
        "Move a Jira status into “{destination}”. It will be removed from its old column."
    )));
    intro.set_wrap(true);
    intro.set_xalign(0.0);
    content.append(&intro);
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Find project or status"));
    content.append(&search);

    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    list.add_css_class("boxed-list");
    let mut searchable = Vec::new();
    for status in candidates {
        let source = columns.iter()
            .find(|column| column.statuses.contains(&status.reference()));
        let old_name = source.map(|column| column_label(column, &columns, &projects))
            .unwrap_or_else(|| "Unmapped".into());
        let row = gtk::ListBoxRow::new();
        row.set_activatable(false);
        let contents = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        contents.set_margin_top(8);
        contents.set_margin_bottom(8);
        contents.set_margin_start(10);
        contents.set_margin_end(10);
        let labels = gtk::Box::new(gtk::Orientation::Vertical, 3);
        labels.set_hexpand(true);
        let name = gtk::Label::new(Some(&format!("{} · {}", status.project_key, status.name)));
        name.set_xalign(0.0);
        name.add_css_class("heading");
        labels.append(&name);
        let current = gtk::Label::new(Some(&format!("Currently in: {old_name}")));
        current.set_xalign(0.0);
        current.add_css_class("dim-label");
        current.set_ellipsize(gtk::pango::EllipsizeMode::End);
        labels.append(&current);
        contents.append(&labels);
        let add = gtk::Button::with_label("Add");
        contents.append(&add);
        row.set_child(Some(&contents));
        list.append(&row);
        searchable.push((row, format!("{} {} {old_name}", status.project_key, status.name).to_lowercase()));

        let ui = ui.clone();
        let state = state.clone();
        let rows = rows.clone();
        let editor = editor.clone();
        let picker = picker.clone();
        let controls = controls.clone();
        add.connect_clicked(move |_| {
            state.borrow_mut().settings.move_status(
                &status.reference(), Some(target), &status.name
            );
            refresh_column_editor(&ui, &state, &rows, &editor, &controls);
            picker.close();
        });
    }
    {
        search.connect_search_changed(move |entry| {
            let query = entry.text().to_lowercase();
            for (row, text) in &searchable {
                row.set_visible(text.contains(&query));
            }
        });
    }

    let scroller = gtk::ScrolledWindow::new();
    scroller.set_vexpand(true);
    scroller.set_child(Some(&list));
    content.append(&scroller);
    if list.first_child().is_none() {
        let empty = gtk::Label::new(Some("All available Jira statuses are already in this column."));
        empty.set_wrap(true);
        content.append(&empty);
    }
    let cancel = gtk::Button::with_label("Close");
    cancel.set_halign(gtk::Align::End);
    content.append(&cancel);
    picker.set_child(Some(&content));
    {
        let picker = picker.clone();
        cancel.connect_clicked(move |_| picker.close());
    }
    picker.present();
    search.grab_focus();
}

fn confirm_column_reset(
    ui: &Ui,
    state: &Rc<RefCell<State>>,
    rows: &gtk::Box,
    editor: &gtk::Window,
    controls: &ColumnOrderControls,
) {
    let dialog = gtk::Window::builder()
        .title("Reset board columns?")
        .transient_for(editor)
        .modal(true)
        .resizable(false)
        .default_width(430)
        .build();
    crate::dialog::close_on_escape(&dialog);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 14);
    content.set_margin_top(20);
    content.set_margin_bottom(20);
    content.set_margin_start(20);
    content.set_margin_end(20);
    let message = gtk::Label::new(Some(
        "Restore suggested column order and default status groups? Jira statuses \
         with matching names will be grouped automatically. Your selected projects \
         will be kept."
    ));
    message.set_wrap(true);
    message.set_xalign(0.0);
    content.append(&message);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let reset = gtk::Button::with_label("Reset");
    reset.add_css_class("destructive-action");
    actions.append(&cancel);
    actions.append(&reset);
    content.append(&actions);
    dialog.set_child(Some(&content));
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| dialog.close());
    }
    {
        let ui = ui.clone();
        let state = state.clone();
        let rows = rows.clone();
        let editor = editor.clone();
        let dialog = dialog.clone();
        let controls = controls.clone();
        reset.connect_clicked(move |_| {
            let statuses = state.borrow().statuses.clone();
            state.borrow_mut().settings.reset_columns(&statuses);
            refresh_column_editor(&ui, &state, &rows, &editor, &controls);
            dialog.close();
        });
    }
    dialog.present();
}

fn refresh_column_editor(
    ui: &Ui,
    state: &Rc<RefCell<State>>,
    rows: &gtk::Box,
    editor: &gtk::Window,
    controls: &ColumnOrderControls,
) {
    save_settings(ui, state);
    render_board(ui, &state.borrow());
    rebuild_editor(rows, ui, state, editor, controls);
}

fn current_view(ui: &Ui, state: &State) -> ViewSettings {
    ViewSettings {
        scope: state.issue_scope,
        active_sprint_only: state.active_sprint_only,
        project_filter: ui.project_filter.borrow().clone(),
        search: ui.search.text().to_string(),
        collapsed_columns: ui.collapsed_columns.borrow().clone(),
        open_issue: ui.remembered_issue.borrow().clone(),
    }
}

fn save_view(ui: &Ui, state: &State) {
    if ui.restoring_view.get() { return; }
    if let Some(account) = &state.account
        && let Err(error) = preferences::save_view(&account.base_url, &current_view(ui, state))
    {
        show_error(ui, &format!("Could not save view: {error}"));
    }
}

fn queue_layout_save(
    layout: &Rc<RefCell<UiLayout>>,
    timer: &Rc<RefCell<Option<glib::SourceId>>>,
) {
    if let Some(source) = timer.borrow_mut().take() {
        source.remove();
    }
    let layout = layout.clone();
    let timer_ref = timer.clone();
    let source = glib::timeout_add_local(Duration::from_millis(350), move || {
        timer_ref.borrow_mut().take();
        if let Err(error) = preferences::save_layout(&layout.borrow()) {
            eprintln!("Could not save UI layout: {error}");
        }
        glib::ControlFlow::Break
    });
    *timer.borrow_mut() = Some(source);
}

fn save_settings(ui: &Ui, state: &Rc<RefCell<State>>) {
    let (url, settings) = {
        let s = state.borrow();
        (s.account.as_ref().map(|a| a.base_url.clone()), s.settings.clone())
    };
    if let Some(url) = url
        && let Err(error) = preferences::save(&url, &settings)
    {
        show_error(ui, &format!("Could not save board settings: {error}"));
    }
}

fn column_label(
    column: &preferences::Column,
    all_columns: &[preferences::Column],
    projects: &[String],
) -> String {
    // The common case (ART: Open + AFB: Open) is just "Open".
    // Disambiguate only if the user has deliberately split equal-named columns.
    let duplicate = all_columns.iter().filter(|candidate| {
        candidate.title.eq_ignore_ascii_case(&column.title)
            && candidate.statuses.iter().any(|s| projects.contains(&s.project_key))
    }).count() > 1;
    if !duplicate {
        return column.title.clone();
    }
    let mut project_keys: Vec<&str> = column.statuses.iter()
        .filter(|status| projects.contains(&status.project_key))
        .map(|status| status.project_key.as_str())
        .collect();
    project_keys.sort_unstable();
    project_keys.dedup();
    format!("{} · {}", column.title, project_keys.join(", "))
}

fn visible_board_groups<'a>(
    settings: &BoardSettings,
    issues: &'a [Issue],
    search: &str,
) -> Vec<(String, Vec<&'a Issue>)> {
    let text = search.to_lowercase();
    let mut groups: Vec<(String, Vec<&Issue>, Vec<preferences::StatusRef>)> = settings.columns.iter()
        .filter(|column| column.statuses.iter()
            .any(|status| settings.projects.contains(&status.project_key)))
        .map(|column| (
            column_label(column, &settings.columns, &settings.projects),
            Vec::new(),
            column.statuses.clone(),
        ))
        .collect();

    for issue in issues {
        // Epics organize work; only their child issues should appear as cards.
        if issue.is_epic {
            continue;
        }
        if !text.is_empty()
            && !issue.key.to_lowercase().contains(&text)
            && !issue.summary.to_lowercase().contains(&text)
            && !issue.status.to_lowercase().contains(&text)
            && !settings.local_labels.get(&issue.key).is_some_and(|labels| {
                labels.iter().any(|label| label.to_lowercase().contains(&text))
            })
            && !issue.epic.as_ref().is_some_and(|epic| {
                epic.key.to_lowercase().contains(&text)
                    || epic.summary.to_lowercase().contains(&text)
            })
        {
            continue;
        }
        let reference = preferences::StatusRef {
            project_key: issue.project_key.clone(),
            status_id: issue.status_id.clone(),
        };
        if let Some((_, matches, _)) = groups.iter_mut()
            .find(|(_, _, statuses)| statuses.contains(&reference))
        {
            matches.push(issue);
        } else if let Some((_, matches, _)) = groups.iter_mut()
            .find(|(_, _, statuses)| statuses.is_empty())
        {
            matches.push(issue);
        } else {
            // Keep the fallback separate from a real, user-configured
            // column named "Other", including its visible label.
            let name = if groups.iter().any(|(title, _, _)| title == "Other") {
                "Unmapped"
            } else {
                "Other"
            };
            groups.push((name.into(), vec![issue], Vec::new()));
        }
    }

    // Empty columns remain in board settings and the column editor.
    // Only the current scope/search result determines what is rendered.
    groups.into_iter()
        .filter_map(|(name, matches, _)| (!matches.is_empty()).then_some((name, matches)))
        .collect()
}


fn install_issue_swipe(ui: &Ui) {
    // Attach only to the inspector: the board uses horizontal touchpad
    // scrolling to move between columns and must keep that behavior.
    let controller = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    let gesture = Rc::new(RefCell::new(IssueSwipe::default()));
    {
        let gesture = gesture.clone();
        controller.connect_scroll_begin(move |_| gesture.borrow_mut().begin());
    }
    {
        let gesture = gesture.clone();
        controller.connect_scroll(move |controller, dx, dy| {
            gesture.borrow_mut().update(
                dx, dy, controller.unit() == gtk::gdk::ScrollUnit::Surface,
            );
            // Don't interfere with vertical scrolling or child widgets.
            glib::Propagation::Proceed
        });
    }
    {
        let ui = ui.clone();
        controller.connect_scroll_end(move |_| {
            let direction = gesture.borrow_mut().finish();
            if let Some(back) = direction {
                navigate_issue_history(&ui, back);
            }
        });
    }
    ui.detail_panel.add_controller(controller);
}

/// Standard extra mouse buttons used for browser Back/Forward on Linux.
fn mouse_history_direction(button: u32) -> Option<bool> {
    match button {
        8 => Some(true),  // Back
        9 => Some(false), // Forward
        _ => None,
    }
}

fn install_mouse_history_buttons(ui: &Ui) {
    // A raw controller avoids GTK GestureClick's bookkeeping of buttons 8/9.
    // Handle releases rather than presses, so a navigation that rebuilds
    // the inspector cannot invalidate a still-active press on a child widget.
    let controller = gtk::EventControllerLegacy::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    let event_ui = ui.clone();
    controller.connect_event(move |_, event| {
        if !event_ui.detail_panel.is_visible()
            || event.event_type() != gtk::gdk::EventType::ButtonRelease
        {
            return glib::Propagation::Proceed;
        }
        let Some(button) = event.downcast_ref::<gtk::gdk::ButtonEvent>() else {
            return glib::Propagation::Proceed;
        };
        if let Some(back) = mouse_history_direction(button.button()) {
            navigate_issue_history(&event_ui, back);
        }
        // Leave mouse event processing alone for buttons and other widgets.
        glib::Propagation::Proceed
    });
    ui.window.add_controller(controller);
}

fn update_history_buttons(ui: &Ui) {
    let history = ui.issue_history.borrow();
    ui.history_back.set_sensitive(history.can_go_back());
    ui.history_forward.set_sensitive(history.can_go_forward());
}

fn clear_issue_history(ui: &Ui) {
    *ui.issue_history.borrow_mut() = IssueHistory::default();
    update_history_buttons(ui);
}

fn navigate_issue_history(ui: &Ui, back: bool) {
    let issue = {
        let mut history = ui.issue_history.borrow_mut();
        if back { history.back() } else { history.forward() }
    };
    if let Some(issue) = issue {
        // This is already the history's current entry; visit() won't append it.
        open_issue(ui, &issue, None);
        if !ui.state.borrow().busy {
            render_board(ui, &ui.state.borrow());
        }
    }
}

fn dismiss_issue_details(ui: &Ui) {
    close_issue_details(ui);
    *ui.remembered_issue.borrow_mut() = None;
    save_view(ui, &ui.state.borrow());
}

fn close_issue_details(ui: &Ui) {
    ui.pending_direct_issue.borrow_mut().take();
    remember_visible_detail_width(ui);
    let previous_form = ui.transition_form.borrow_mut().take();
    if let Some(form) = previous_form {
        form.close();
    }
    close_issue_pane(&ui.detail_panel, &ui.selected_issue, &ui.selected_button);
}

fn close_issue_pane(
    panel: &gtk::Box,
    selected_issue: &Rc<RefCell<Option<String>>>,
    selected_button: &Rc<RefCell<Option<gtk::Button>>>,
) {
    panel.set_visible(false);
    *selected_issue.borrow_mut() = None;
    if let Some(button) = selected_button.borrow_mut().take() {
        button.remove_css_class("selected-issue");
    }
}

fn filter_project_groups(groups: &mut Vec<(String, Vec<&Issue>)>, project: Option<&str>) {
    if let Some(project) = project {
        for (_, issues) in groups.iter_mut() {
            issues.retain(|issue| issue.project_key == project);
        }
        groups.retain(|(_, issues)| !issues.is_empty());
    }
}

fn pinned_issue_refs<'a>(
    settings: &BoardSettings,
    issues: &'a [Issue],
    loaded_pins: &'a [Issue],
) -> Vec<&'a Issue> {
    settings.pinned_issues.iter().filter_map(|key| {
        loaded_pins.iter().chain(issues.iter())
            .find(|issue| issue.key == *key && !issue.is_epic)
    }).collect()
}

fn style_pin_button(button: &gtk::Button, pinned: bool) {
    if pinned {
        button.add_css_class("pin-active");
        button.set_tooltip_text(Some("Unpin issue"));
    } else {
        button.remove_css_class("pin-active");
        button.set_tooltip_text(Some("Pin issue"));
    }
}

fn toggle_pinned_issue(ui: &Ui, issue: &Issue) {
    let (base_url, settings, pinned) = {
        let mut state = ui.state.borrow_mut();
        let pinned = state.settings.toggle_pinned(&issue.key);
        if pinned && !state.pinned_issues.iter().any(|item| item.key == issue.key) {
            state.pinned_issues.push(issue.clone());
        }
        (
            state.account.as_ref().map(|account| account.base_url.clone()),
            state.settings.clone(),
            pinned,
        )
    };
    if let Some(base_url) = base_url {
        if let Err(error) = preferences::save(&base_url, &settings) {
            show_error(ui, &format!("Could not save pinned issues: {error}"));
        } else if let Err(error) = preferences::record_activity(
            &base_url, &issue.key, if pinned { "Pinned ticket" } else { "Unpinned ticket" },
        ) {
            show_error(ui, &format!("Could not save activity history: {error}"));
        }
    }
    render_board(ui, &ui.state.borrow());
}

/// Show the most recent app-side action for tickets still present in the bounded history.
fn board_activity(site: &str) -> HashMap<String, String> {
    if site.is_empty() { return HashMap::new(); }
    let entries = match preferences::load_activity(site) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("Could not read ticket activity indicators: {error}");
            return HashMap::new();
        }
    };
    let mut activity = HashMap::new();
    for entry in entries {
        activity.entry(entry.key).or_insert(entry.action);
    }
    activity
}

fn render_pinned_section(ui: &Ui, state: &State, activity: &HashMap<String, String>) {
    clear_box(&ui.pinned_box);
    let pinned = pinned_issue_refs(&state.settings, &state.issues, &state.pinned_issues);
    let has_pins = !pinned.is_empty();
    ui.pinned_section.set_visible(has_pins);
    ui.pinned_count.set_text(&pinned.len().to_string());
    ui.pinned_count.set_visible(has_pins);
    ui.pinned_scroll.set_visible(has_pins);
    if !has_pins {
        return;
    }
    let base_url = state.account.as_ref().map(|account| account.base_url.as_str()).unwrap_or("");
    for issue in pinned {
        ui.pinned_box.append(&pinned_issue_tile(
            issue, ui, base_url, state.account.as_ref(), state.generation, activity,
        ));
    }
}

fn render_board(ui: &Ui, state: &State) {
    clear_box(&ui.board_box);
    *ui.selected_button.borrow_mut() = None;
    if state.settings.projects.is_empty() {
        ui.pinned_section.set_visible(false);
        close_issue_details(ui);
        show_empty(&ui.board_box, "Choose projects", "Use Projects… to set up your board.");
        return;
    }
    let site = state.account.as_ref().map(|account| account.base_url.as_str()).unwrap_or("");
    let activity = board_activity(site);
    render_pinned_section(ui, state, &activity);
    if let Some(key) = ui.selected_issue.borrow().as_deref() {
        style_pin_button(
            &ui.pin_detail,
            state.settings.pinned_issues.iter().any(|pinned| pinned == key),
        );
    }
    let search = ui.search.text();
    let mut groups = visible_board_groups(&state.settings, &state.issues, search.as_str());
    filter_project_groups(&mut groups, ui.project_filter.borrow().as_deref());
    let shown = groups.iter().map(|(_, issues)| issues.len()).sum::<usize>();
    if ui.project_filter.borrow().is_some() || !search.is_empty() {
        ui.status.set_text(&format!("{shown} shown"));
    } else {
        ui.status.set_text(&format!("{} issues", state.issues.len()));
    }
    if let Some(project) = ui.project_filter.borrow().as_deref() {
        ui.projects_label.set_text(&format!("{project} · filtered"));
    } else if !state.settings.projects.is_empty() {
        ui.projects_label.set_text(&format!("Across {}", state.settings.projects.join(" · ")));
    }
    let selected_key = ui.selected_issue.borrow().clone();
    if let Some(key) = selected_key
        && !groups.iter().any(|(_, issues)| issues.iter().any(|issue| issue.key == key))
        && !pinned_issue_refs(&state.settings, &state.issues, &state.pinned_issues)
            .iter().any(|issue| issue.key == key)
        // A directly opened (or restored) ticket may be outside the board's
        // active scope, sprint or text filter. Keep its details visible.
        && !state.recent_issues.iter().any(|issue| issue.key == key)
    {
        close_issue_details(ui);
    }
    if groups.is_empty() {
        show_empty(&ui.board_box, "No matching issues", "No issues match the current filter or search.");
        return;
    }

    let url = state.account.as_ref().map(|a| a.base_url.as_str()).unwrap_or("");
    for (position, (name, issues)) in groups.into_iter().enumerate() {
        let issue_count = issues.len();
        let initially_collapsed = ui.collapsed_columns.borrow().contains(&name);
        let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        column.add_css_class("board-column");
        // Color follows visible column order, including collapsed columns.
        column.add_css_class(&format!("column-tone-{}", column_tone_index(position)));
        if initially_collapsed {
            column.add_css_class("collapsed-column");
        }
        column.set_width_request(if initially_collapsed { COLLAPSED_COLUMN_WIDTH } else { COLUMN_WIDTH });
        column.set_hexpand(false);
        column.set_vexpand(true);

        let expanded = gtk::Box::new(gtk::Orientation::Vertical, 8);
        expanded.set_visible(!initially_collapsed);
        expanded.set_vexpand(true);
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        heading.add_css_class("board-column-header");
        let title = gtk::Label::new(Some(&name));
        title.add_css_class("board-column-title");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        heading.append(&title);
        let count = gtk::Label::new(Some(&issue_count.to_string()));
        count.add_css_class("board-column-count");
        heading.append(&count);
        let collapse = gtk::Button::from_icon_name("pan-start-symbolic");
        collapse.add_css_class("flat");
        collapse.add_css_class("column-collapse");
        collapse.set_tooltip_text(Some(&format!("Collapse {name}")));
        heading.append(&collapse);
        expanded.append(&heading);

        let item_box = gtk::Box::new(gtk::Orientation::Vertical, 7);
        for issue in issues {
            item_box.append(&issue_button(
                issue, ui, url, state.account.as_ref(), state.generation, &activity,
            ));
        }
        let scroll = gtk::ScrolledWindow::new();
        // Reserve space for the scrollbar instead of painting it across cards.
        scroll.set_overlay_scrolling(false);
        scroll.set_child(Some(&item_box));
        scroll.set_vexpand(true);
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        expanded.append(&scroll);
        column.append(&expanded);

        let collapsed = gtk::Box::new(gtk::Orientation::Vertical, 0);
        collapsed.set_visible(initially_collapsed);
        collapsed.set_vexpand(true);
        let expand = gtk::Button::new();
        expand.add_css_class("flat");
        expand.add_css_class("collapsed-expand");
        expand.set_hexpand(true);
        expand.set_tooltip_text(Some(&format!("Expand {name}")));
        let collapsed_content = gtk::Box::new(gtk::Orientation::Vertical, 9);
        collapsed_content.set_halign(gtk::Align::Center);
        let expand_icon = gtk::Image::from_icon_name("pan-end-symbolic");
        collapsed_content.append(&expand_icon);
        let collapsed_title = gtk::Label::new(Some(&name));
        collapsed_title.add_css_class("collapsed-title");
        collapsed_title.set_wrap(true);
        collapsed_title.set_justify(gtk::Justification::Center);
        collapsed_title.set_max_width_chars(12);
        collapsed_title.set_xalign(0.5);
        collapsed_content.append(&collapsed_title);
        let collapsed_count = gtk::Label::new(Some(&issue_count.to_string()));
        collapsed_count.add_css_class("collapsed-count");
        collapsed_content.append(&collapsed_count);
        expand.set_child(Some(&collapsed_content));
        collapsed.append(&expand);
        column.append(&collapsed);

        {
            let collapsed_columns = ui.collapsed_columns.clone();
            let name = name.clone();
            let ui = ui.clone();
            let column = column.downgrade();
            let expanded = expanded.downgrade();
            let collapsed = collapsed.downgrade();
            collapse.connect_clicked(move |_| {
                let (Some(column), Some(expanded), Some(collapsed)) =
                    (column.upgrade(), expanded.upgrade(), collapsed.upgrade()) else { return };
                collapsed_columns.borrow_mut().insert(name.clone());
                save_view(&ui, &ui.state.borrow());
                expanded.set_visible(false);
                collapsed.set_visible(true);
                column.set_width_request(COLLAPSED_COLUMN_WIDTH);
                column.add_css_class("collapsed-column");
            });
        }
        {
            let collapsed_columns = ui.collapsed_columns.clone();
            let ui = ui.clone();
            let column = column.downgrade();
            let expanded = expanded.downgrade();
            let collapsed = collapsed.downgrade();
            expand.connect_clicked(move |_| {
                let (Some(column), Some(expanded), Some(collapsed)) =
                    (column.upgrade(), expanded.upgrade(), collapsed.upgrade()) else { return };
                collapsed_columns.borrow_mut().remove(&name);
                save_view(&ui, &ui.state.borrow());
                collapsed.set_visible(false);
                expanded.set_visible(true);
                column.set_width_request(COLUMN_WIDTH);
                column.remove_css_class("collapsed-column");
            });
        }
        ui.board_box.append(&column);
    }
}

// The Epic label is inside a ticket card, but it navigates independently:
// never let GTK's default hyperlink handler launch the browser.
fn connect_epic_card_navigation(label: &gtk::Label, key: &str, events: &Sender<Event>) {
    let key = key.to_owned();
    let events = events.clone();
    label.connect_activate_link(move |_, _| {
        let _ = events.send(Event::OpenLinkedIssue(key.clone()));
        glib::Propagation::Stop
    });
}

fn issue_button(
    issue: &Issue, ui: &Ui, base_url: &str, account: Option<&Credentials>,
    generation: u64, activity: &HashMap<String, String>,
) -> gtk::Overlay {
    let button = gtk::Button::new();
    button.add_css_class("issue-card");
    button.set_hexpand(true);
    button.set_vexpand(false);
    button.set_tooltip_text(Some(&format!("{} · {}", issue.key, issue.summary)));
    let content = gtk::Box::new(gtk::Orientation::Vertical, 7);
    content.set_hexpand(true);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let meta = gtk::Box::new(gtk::Orientation::Horizontal, 7);
    // Reserve room for the pin action overlay, even with a long issue type.
    meta.set_margin_end(28);
    let kind = issue.kind.to_ascii_lowercase();
    let (kind_icon, kind_class) = match kind.as_str() {
        "bug" => ("dialog-warning-symbolic", "kind-bug"),
        "story" => ("starred-symbolic", "kind-story"),
        _ => ("view-list-symbolic", "kind-task"),
    };
    // GtkCenterBox centres the glyph within its square background, instead of
    // letting GtkBox position the glyph against the leading edge.
    let type_mark = gtk::CenterBox::new();
    type_mark.add_css_class("ticket-type-mark");
    type_mark.add_css_class(kind_class);
    type_mark.set_valign(gtk::Align::Center);
    type_mark.set_size_request(24, 24);
    let kind_image = gtk::Image::from_icon_name(kind_icon);
    kind_image.set_valign(gtk::Align::Center);
    kind_image.set_halign(gtk::Align::Center);
    type_mark.set_center_widget(Some(&kind_image));
    meta.append(&type_mark);
    let key_group = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    key_group.set_hexpand(true);
    let key = gtk::Label::new(Some(&issue.key));
    key.add_css_class("ticket-key");
    key.set_xalign(0.0);
    key_group.append(&key);
    if let Some(action) = activity.get(&issue.key) {
        key_group.append(&activity_indicator(action));
    }
    meta.append(&key_group);
    if !issue.kind.is_empty() {
        let kind = gtk::Label::new(Some(&issue.kind));
        kind.add_css_class("ticket-kind");
        meta.append(&kind);
    }
    // Jira priority names are configurable ("2 - High" is a real example).
    // Display the server value without assigning severity from English text.
    if !issue.priority.is_empty() {
        let badge = gtk::Label::new(Some(&issue.priority));
        badge.add_css_class("ticket-priority");
        meta.append(&badge);
    }
    content.append(&meta);
    let summary = gtk::Label::new(Some(&issue.summary));
    summary.set_xalign(0.0);
    summary.set_wrap(true);
    summary.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    summary.set_max_width_chars(38);
    summary.set_lines(4);
    summary.set_ellipsize(gtk::pango::EllipsizeMode::End);
    summary.add_css_class("ticket-summary");
    content.append(&summary);

    if let Some(labels) = ui.state.borrow().settings.local_labels.get(&issue.key)
        && !labels.is_empty()
    {
        let chips = chip_wrap::ChipWrap::default();
        chips.add_css_class("ticket-local-labels");
        chips.set_hexpand(true);
        populate_local_label_chips(&chips, labels);
        content.append(&chips);
    }

    if let Some(epic) = &issue.epic {
        let epic_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        epic_row.add_css_class("ticket-epic");
        let icon = gtk::Image::from_icon_name("view-grid-symbolic");
        icon.add_css_class("ticket-epic-icon");
        epic_row.append(&icon);
        let title = if epic.summary.is_empty() { &epic.key } else { &epic.summary };
        let label = gtk::Label::new(None);
        label.add_css_class("ticket-epic-label");
        if base_url.is_empty() {
            label.set_text(title);
        } else {
            let url = format!("{base_url}/browse/{}", epic.key);
            label.set_markup(&format!(
                "<a href=\"{}\">{}</a>",
                glib::markup_escape_text(&url),
                glib::markup_escape_text(title),
            ));
            connect_epic_card_navigation(&label, &epic.key, &ui.events);
        }
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_tooltip_text(Some(&format!("{} · {}", epic.key, title)));
        epic_row.append(&label);
        content.append(&epic_row);
    }
    button.set_child(Some(&content));

    if ui.selected_issue.borrow().as_deref() == Some(issue.key.as_str())
        && ui.selected_button.borrow().is_none()
    {
        button.add_css_class("selected-issue");
        *ui.selected_button.borrow_mut() = Some(button.clone());
    }

    connect_issue_open(&button, issue, ui, base_url, account, generation);
    let pin_issue = issue.clone();
    let tile = gtk::Overlay::new();
    tile.add_css_class("issue-tile");
    tile.set_hexpand(true);
    tile.set_child(Some(&button));
    let pin = gtk::Button::from_icon_name("view-pin-symbolic");
    pin.add_css_class("flat");
    pin.add_css_class("ticket-pin");
    pin.set_halign(gtk::Align::End);
    pin.set_valign(gtk::Align::Start);
    pin.set_margin_end(7);
    pin.set_margin_top(7);
    style_pin_button(
        &pin,
        ui.state.borrow().settings.pinned_issues.iter().any(|pinned| pinned == &pin_issue.key),
    );
    {
        let ui = ui.clone();
        pin.connect_clicked(move |_| toggle_pinned_issue(&ui, &pin_issue));
    }
    tile.add_overlay(&pin);
    tile
}

fn show_command_palette(ui: &Ui, state: &Rc<RefCell<State>>, sender: &Sender<Event>) {
    if let Some(palette) = ui.palette_window.borrow().as_ref() {
        palette.present();
        return;
    }

    let (items, account, project_keys) = {
        let s = state.borrow();
        let mut items = vec![
            PaletteItem::new("Refresh Jira", "Reload issues and project data", "Command",
                "view-refresh-symbolic", true, PaletteCommand::Refresh),
            PaletteItem::new("Choose projects", "Manage projects on the unified board", "Command",
                "view-grid-symbolic", true, PaletteCommand::ChooseProjects),
            PaletteItem::new("Search on board", "Focus the board's local search field", "Command",
                "system-search-symbolic", false, PaletteCommand::FocusBoardSearch),
            PaletteItem::new("All worktrees", "Manage Git worktrees in all local repositories",
                "Command", "folder-symbolic", true, PaletteCommand::AllWorktrees),
            PaletteItem::new("Activity history", "Recent ticket changes and worktree actions",
                "Command", "document-open-recent-symbolic", true, PaletteCommand::ActivityHistory),
        ];
        if !s.statuses.is_empty() {
            items.push(PaletteItem::new("Edit columns", "Reorder and configure workflow columns",
                "Command", "emblem-system-symbolic", true, PaletteCommand::EditColumns));
        }
        let selected = ui.selected_issue.borrow().as_ref().and_then(|key| {
            s.issues.iter().chain(s.pinned_issues.iter()).chain(s.recent_issues.iter())
                .find(|issue| &issue.key == key)
        });
        if let Some(issue) = selected {
            let pin_action = if s.settings.pinned_issues.contains(&issue.key) {
                "Unpin current ticket"
            } else {
                "Pin current ticket"
            };
            items.push(PaletteItem::new(pin_action, &issue.key, "Ticket action",
                "view-pin-symbolic", true, PaletteCommand::TogglePin(issue.clone())));
            items.push(PaletteItem::new("Git worktrees", &issue.key, "Ticket action",
                "folder-symbolic", true, PaletteCommand::ManageWorktree(issue.clone())));
            items.push(PaletteItem::new("Open current ticket in Jira", &issue.key, "Ticket action",
                "web-browser-symbolic", false, PaletteCommand::OpenInJira(issue.clone())));
        }
        items.push(PaletteItem::new("All projects", "Remove the local project filter", "Project",
            "view-grid-symbolic", false, PaletteCommand::FilterProject(None)));
        for key in &s.settings.projects {
            let title = s.projects.iter().find(|project| &project.key == key)
                .map(|project| format!("{} · {}", project.key, project.name))
                .unwrap_or_else(|| key.clone());
            items.push(PaletteItem::new(title, "Filter unified board to this project",
                "Project", "folder-symbolic", false,
                PaletteCommand::FilterProject(Some(key.clone()))));
        }

        let mut seen = HashSet::new();
        for issue in &s.recent_issues {
            if seen.insert(issue.key.clone()) {
                items.push(PaletteItem::new(issue.key.clone(), issue.summary.clone(),
                    "Recent", "document-open-recent-symbolic", true,
                    PaletteCommand::OpenIssue(issue.clone())));
            }
        }
        for issue in s.issues.iter()
            .chain(s.pinned_issues.iter())
            .chain(s.issue_cache.values().flat_map(|issues| issues.iter()))
        {
            if seen.insert(issue.key.clone()) {
                items.push(PaletteItem::new(issue.key.clone(), issue.summary.clone(),
                    "Ticket", "view-list-symbolic", false,
                    PaletteCommand::OpenIssue(issue.clone())));
            }
        }
        (items, s.account.clone(), s.settings.projects.clone())
    };

    let ui_for_action = ui.clone();
    let state_for_action = state.clone();
    let sender_for_action = sender.clone();
    let on_activate: Rc<dyn Fn(PaletteCommand)> = Rc::new(move |action| {
        match action {
            PaletteCommand::OpenIssue(issue) => {
                open_issue(&ui_for_action, &issue, None);
            }
            PaletteCommand::OpenIssueByKey(key) => {
                open_issue_by_key(&ui_for_action, &key);
            }
            PaletteCommand::Transition { issue_key, transition } => {
                if ui_for_action.transition_busy.get() {
                    ui_for_action.toast.add_toast(adw::Toast::new("A transition is already running"));
                    return;
                }
                if ui_for_action.selected_issue.borrow().as_deref() != Some(issue_key.as_str()) {
                    ui_for_action.toast.add_toast(adw::Toast::new("Select the ticket to run its transition"));
                    return;
                }
                let account = state_for_action.borrow().account.clone();
                if let Some(account) = account {
                    transition_ui::activate_transition(
                        &ui_for_action.window, &issue_key, account.mode == AuthMode::Cloud,
                        transition,
                        transition_submit(&ui_for_action, &state_for_action, &sender_for_action, &issue_key),
                        transition_form_opened(&ui_for_action),
                    );
                }
            }
            PaletteCommand::FilterProject(project) => {
                *ui_for_action.project_filter.borrow_mut() = project;
                update_project_label(&ui_for_action, &state_for_action);
                save_view(&ui_for_action, &state_for_action.borrow());
                render_board(&ui_for_action, &state_for_action.borrow());
            }
            PaletteCommand::ChooseProjects => {
                show_project_picker(&ui_for_action, &state_for_action, &sender_for_action);
            }
            PaletteCommand::EditColumns => {
                show_column_editor(&ui_for_action, &state_for_action);
            }
            PaletteCommand::Refresh => {
                let account = { state_for_action.borrow().account.clone() };
                if let Some(account) = account {
                    start_refresh(&ui_for_action, &state_for_action, &sender_for_action, account, false);
                } else {
                    show_login(&ui_for_action, &state_for_action, &sender_for_action);
                }
            }
            PaletteCommand::AllWorktrees => {
                show_all_worktrees(&ui_for_action);
            }
            PaletteCommand::ActivityHistory => {
                show_activity_history(&ui_for_action, false);
            }
            PaletteCommand::FocusBoardSearch => {
                ui_for_action.search.grab_focus();
            }
            PaletteCommand::TogglePin(issue) => {
                toggle_pinned_issue(&ui_for_action, &issue);
            }
            PaletteCommand::ManageWorktree(issue) => {
                if let Some(account) = state_for_action.borrow().account.as_ref() {
                    let site = account.base_url.clone();
                    let dialog = crate::git_ui::show(
                        &ui_for_action.window, &site, &issue.key, &issue.summary,
                        Some(issue.clone()), Some(account.clone()),
                    );
                    let panel = ui_for_action.development.clone();
                    let activity_events = ui_for_action.events.clone();
                    let key = issue.key;
                    let selected = ui_for_action.selected_issue.clone();
                    dialog.connect_close_request(move |_| {
                        if selected.borrow().as_deref() == Some(key.as_str()) {
                            panel.refresh_current();
                        }
                        let _ = activity_events.send(Event::ActivityChanged);
                        glib::Propagation::Proceed
                    });
                }
            }
            PaletteCommand::OpenInJira(issue) => {
                if let Some(account) = state_for_action.borrow().account.as_ref() {
                    let url = format!("{}/browse/{}", account.base_url.trim_end_matches('/'), issue.key);
                    let _ = gtk::gio::AppInfo::launch_default_for_uri(
                        &url, None::<&gtk::gio::AppLaunchContext>,
                    );
                }
            }
        }
    });
    let palette = command_palette::open(
        &ui.window, items, account, project_keys, ui.selected_issue.borrow().clone(), on_activate,
    );
    let weak_slot = Rc::downgrade(&ui.palette_window);
    palette.connect_close_request(move |window| {
        if let Some(slot) = weak_slot.upgrade() {
            let current = slot.borrow().as_ref().is_some_and(|existing| existing == window);
            if current {
                slot.borrow_mut().take();
            }
        }
        glib::Propagation::Proceed
    });
    *ui.palette_window.borrow_mut() = Some(palette);
}

/// The pointer must start on the splitter, not on any widget inside the panel.
fn pointer_on_detail_splitter(x: f64, position: i32) -> bool {
    (x - f64::from(position)).abs() <= 16.0
}

/// Only save the width of a fully allocated, visible inspector. GtkPaned
/// changes its position automatically when the window or its children resize;
/// those notifications are not user-initiated splitter movements.
fn remember_visible_detail_width(ui: &Ui) {
    if !ui.detail_panel.is_visible() || ui.restoring_detail_width.get() {
        return;
    }
    let width = ui.detail_panel.width();
    let available = ui.inner_split.width();
    if available < 640 || !(320..=2048).contains(&width) || width > available {
        return;
    }
    ui.saved_detail_width.set(width);
    if ui.layout.borrow().detail_width != width {
        ui.layout.borrow_mut().detail_width = width;
        queue_layout_save(&ui.layout, &ui.layout_save_timer);
    }
}

/// Save after GTK has allocated the new position, not during the input event
/// (when the end child's reported width may still be from the previous frame).
fn capture_detail_width_after_layout(ui: &Ui) {
    let ui = ui.clone();
    let frames = Rc::new(Cell::new(0_u8));
    let paned = ui.inner_split.clone();
    paned.add_tick_callback(move |_, _| {
        frames.set(frames.get() + 1);
        if frames.get() < 2 {
            glib::ControlFlow::Continue
        } else {
            remember_visible_detail_width(&ui);
            glib::ControlFlow::Break
        }
    });
}

/// GtkPaned has no user-resize signal: notify::position also fires during
/// automatic allocation. Observe raw pointer events without claiming GTK's
/// own drag gesture, and save the final allocated child width on release.
fn watch_detail_resize(ui: &Ui) {
    let drag_started_on_handle = Rc::new(Cell::new(false));
    let observer = gtk::EventControllerLegacy::new();
    observer.set_propagation_phase(gtk::PropagationPhase::Capture);
    let ui_events = ui.clone();
    observer.connect_event(move |_, event| {
        match event.event_type() {
            gtk::gdk::EventType::ButtonPress | gtk::gdk::EventType::TouchBegin => {
                let on_handle = event.position().and_then(|(x, y)| {
                    ui_events.window.compute_point(
                        &ui_events.inner_split,
                        &gtk::graphene::Point::new(x as f32, y as f32),
                    )
                }).is_some_and(|point| {
                    ui_events.detail_panel.is_visible()
                        && pointer_on_detail_splitter(
                            f64::from(point.x()), ui_events.inner_split.position(),
                        )
                });
                drag_started_on_handle.set(on_handle);
            }
            gtk::gdk::EventType::ButtonRelease | gtk::gdk::EventType::TouchEnd => {
                if drag_started_on_handle.replace(false) {
                    capture_detail_width_after_layout(&ui_events);
                }
            }
            gtk::gdk::EventType::TouchCancel => drag_started_on_handle.set(false),
            _ => {}
        }
        glib::Propagation::Proceed
    });
    // Capture at the window, before GTK's own Paned drag gesture claims events.
    ui.window.add_controller(observer);

    // GtkPaned also supports resizing its handle with the keyboard.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let ui_keys = ui.clone();
    keys.connect_key_released(move |_, key, _, _| {
        if ui_keys.inner_split.has_focus()
            && matches!(
                key,
                gtk::gdk::Key::Left | gtk::gdk::Key::Right |
                gtk::gdk::Key::KP_Left | gtk::gdk::Key::KP_Right |
                gtk::gdk::Key::Home | gtk::gdk::Key::End
            )
        {
            capture_detail_width_after_layout(&ui_keys);
        }
    });
    ui.inner_split.add_controller(keys);
}

fn detail_split_position(available: i32, separator: i32, preferred_width: i32) -> Option<i32> {
    if available < 640 {
        return None;
    }
    let separator = separator.clamp(0, 24);
    let width = preferred_width.min(available - separator - 300).max(320);
    Some(available - separator - width)
}

fn restore_detail_width(paned: &gtk::Paned, panel: &gtk::Box, preferred_width: i32) {
    let available = paned.width();
    // Account for the separator: end-child width is NOT width - position.
    let separator = available - paned.position() - panel.width();
    if let Some(position) = detail_split_position(available, separator, preferred_width) {
        paned.set_position(position);
    }
}

/// Resolve a link from any rich-text surface, even when the issue is not on
/// the current board. The pending key protects against out-of-order responses.
fn open_issue_by_key(ui: &Ui, key: &str) {
    let key = key.to_ascii_uppercase();
    let cached = {
        let state = ui.state.borrow();
        state.recent_issues.iter()
            .chain(state.issues.iter())
            .chain(state.pinned_issues.iter())
            .chain(state.issue_cache.values().flat_map(|issues| issues.iter()))
            .find(|issue| issue.key == key)
            .cloned()
    };
    if let Some(issue) = cached {
        open_issue(ui, &issue, None);
        if !ui.state.borrow().busy {
            render_board(ui, &ui.state.borrow());
        }
        return;
    }

    let (account, generation) = {
        let state = ui.state.borrow();
        (state.account.clone(), state.generation)
    };
    let Some(account) = account else {
        show_error(ui, "Connect to Jira to open this ticket");
        return;
    };
    *ui.pending_direct_issue.borrow_mut() = Some(key.clone());
    ui.toast.add_toast(adw::Toast::new(&format!("Opening {key}…")));
    let events = ui.events.clone();
    thread::spawn(move || {
        let result = JiraClient::new(account)
            .and_then(|client| client.issue_by_key(&key))
            .map_err(|error| error.to_string());
        let _ = events.send(Event::PaletteIssueLoaded(generation, key, Box::new(result)));
    });
}

fn issue_link_handler(ui: &Ui) -> issue_detail::OpenIssueLink {
    let events = ui.events.clone();
    Rc::new(move |key| {
        let _ = events.send(Event::OpenLinkedIssue(key.to_owned()));
    })
}

fn open_issue(ui: &Ui, issue: &Issue, source_button: Option<&gtk::Button>) {
    // A Jira navigation action should always reveal the board inspector.
    ui.tabs.set_selected_page(&ui.board_tab);
    ui.pending_direct_issue.borrow_mut().take();
    let previous_form = ui.transition_form.borrow_mut().take();
    if let Some(form) = previous_form {
        form.close();
    }
    if let Some(previous) = ui.selected_button.borrow_mut().take() {
        previous.remove_css_class("selected-issue");
    }
    if let Some(button) = source_button {
        button.add_css_class("selected-issue");
        *ui.selected_button.borrow_mut() = Some(button.clone());
    }
    *ui.selected_issue.borrow_mut() = Some(issue.key.clone());
    ui.issue_history.borrow_mut().visit(issue);
    update_history_buttons(ui);
    *ui.remembered_issue.borrow_mut() = Some(issue.key.clone());
    save_view(ui, &ui.state.borrow());

    let (account, generation) = {
        let mut state = ui.state.borrow_mut();
        state.recent_issues.retain(|recent| recent.key != issue.key);
        state.recent_issues.insert(0, issue.clone());
        state.recent_issues.truncate(12);
        (state.account.clone(), state.generation)
    };
    let base_url = account.as_ref().map(|account| account.base_url.as_str()).unwrap_or("");
    ui.detail_heading.set_text(&issue.key);
    ui.open_in_jira.set_visible(!base_url.is_empty());
    ui.pin_detail.set_visible(true);
    style_pin_button(&ui.pin_detail,
        ui.state.borrow().settings.pinned_issues.iter().any(|key| key == &issue.key));
    render_issue_detail(ui, issue, base_url);
    ui.development.set_issue_context(issue, account.clone());
    ui.development.refresh(base_url, &issue.key, &issue.summary,
        should_show_worktree_panel(ui, issue));
    ui.pull_requests.refresh(account.clone(), &issue.key);
    if !ui.detail_panel.is_visible() {
        // Restore after GTK has allocated the newly visible pane. Until then,
        // position notifications must not overwrite the saved user preference.
        ui.restoring_detail_width.set(true);
        ui.detail_panel.set_visible(true);
        restore_detail_width(&ui.inner_split, &ui.detail_panel, ui.saved_detail_width.get());
        let width = ui.saved_detail_width.clone();
        let panel = ui.detail_panel.downgrade();
        let restoring = ui.restoring_detail_width.clone();
        let frames = Rc::new(Cell::new(0_u8));
        ui.inner_split.add_tick_callback(move |paned, _| {
            if let Some(panel) = panel.upgrade() {
                restore_detail_width(paned, &panel, width.get());
            }
            frames.set(frames.get() + 1);
            if frames.get() < 2 {
                glib::ControlFlow::Continue
            } else {
                restoring.set(false);
                glib::ControlFlow::Break
            }
        });
    }
    request_transitions(&ui.detail_actions, &ui.detail_request, &ui.events,
        account.clone(), generation, &issue.key);
    request_issue_comments(ui, account.clone(), generation, &issue.key);
    request_issue_children(ui, account.clone(), generation, &issue.key);
    if let Some(account) = account {
        load_issue_images(&ui.events, account, issue, generation);
    }
}


fn populate_local_label_chips(flow: &chip_wrap::ChipWrap, labels: &[String]) {
    flow.clear();
    for text in labels {
        let pill = gtk::Label::new(Some(text));
        pill.add_css_class("local-label-pill");
        pill.set_max_width_chars(25);
        pill.set_ellipsize(gtk::pango::EllipsizeMode::End);
        pill.set_tooltip_text(Some(text));
        flow.append(&pill);
    }
}

fn populate_editable_local_label_chips(
    flow: &chip_wrap::ChipWrap, labels: &[String], ui: &Ui, key: &str,
) {
    // The details and the board share the same content-sized wrapping layout,
    // but only detail chips expose a direct remove action.
    flow.clear();
    for text in labels {
        let pill = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        pill.add_css_class("local-label-pill");
        pill.add_css_class("local-label-editable");

        let name = gtk::Label::new(Some(text));
        name.set_max_width_chars(25);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        name.set_tooltip_text(Some(text));
        pill.append(&name);

        let remove = gtk::Button::from_icon_name("window-close-symbolic");
        remove.add_css_class("flat");
        remove.add_css_class("local-label-remove");
        remove.set_tooltip_text(Some(&format!("Remove local label: {text}")));
        let ui = ui.clone();
        let key = key.to_owned();
        let text = text.clone();
        remove.connect_clicked(move |_| {
            change_local_label(&ui, &key, &text, false);
        });
        pill.append(&remove);
        flow.append(&pill);
    }
    // Adding is part of the same wrapping row: '+' follows the last chip,
    // not the right edge of the inspector.
    flow.append(&local_label_menu(ui, key));
}

fn change_local_label(ui: &Ui, key: &str, label: &str, add: bool) -> bool {
    let (site, mut settings) = {
        let state = ui.state.borrow();
        let Some(account) = &state.account else { return false };
        (account.base_url.clone(), state.settings.clone())
    };
    let changed = if add {
        settings.add_local_label(key, label)
    } else {
        settings.remove_local_label(key, label)
    };
    if !changed {
        return false;
    }
    if let Err(error) = preferences::save(&site, &settings) {
        show_error(ui, &format!("Could not save local labels: {error}"));
        return false;
    }
    let labels = settings.local_labels.get(key).cloned().unwrap_or_default();
    ui.state.borrow_mut().settings = settings;
    if ui.selected_issue.borrow().as_deref() == Some(key) {
        populate_editable_local_label_chips(&ui.local_label_chips.borrow(), &labels, ui, key);
    }
    let action = if add {
        format!("Added local label: {}", label.trim())
    } else {
        format!("Removed local label: {label}")
    };
    if let Err(error) = preferences::record_activity(&site, key, &action) {
        show_error(ui, &format!("Could not save activity history: {error}"));
    }
    render_board(ui, &ui.state.borrow());
    true
}

fn local_label_menu(ui: &Ui, key: &str) -> gtk::MenuButton {
    let menu = gtk::MenuButton::new();
    menu.set_icon_name("list-add-symbolic");
    menu.add_css_class("flat");
    menu.set_tooltip_text(Some("Add a local label"));

    let popover = gtk::Popover::new();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    content.set_size_request(230, -1);
    let title = gtk::Label::new(Some("Add local label"));
    title.set_xalign(0.0);
    title.add_css_class("heading");
    content.append(&title);

    let input_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some("New label"));
    entry.set_hexpand(true);
    entry.set_max_length(60);
    input_row.append(&entry);
    let add = gtk::Button::with_label("Add");
    add.add_css_class("suggested-action");
    input_row.append(&add);
    content.append(&input_row);

    let ui = ui.clone();
    let key = key.to_owned();
    let entry_for_click = entry.clone();
    add.connect_clicked(move |_| {
        let label = entry_for_click.text().to_string();
        if change_local_label(&ui, &key, &label, true) {
            entry_for_click.set_text("");
        }
    });
    entry.connect_activate(move |_| add.emit_clicked());
    popover.set_child(Some(&content));
    menu.set_popover(Some(&popover));
    menu
}

fn render_issue_detail(ui: &Ui, issue: &Issue, base_url: &str) {
    let on_issue_link = issue_link_handler(ui);
    let detail = issue_detail::render(
        &ui.detail_box, issue, base_url, &ui.detail_actions, &on_issue_link,
    );
    let chips = chip_wrap::ChipWrap::default();
    chips.set_hexpand(true);
    let labels = ui.state.borrow().settings.local_labels.get(&issue.key)
        .cloned().unwrap_or_default();
    populate_editable_local_label_chips(&chips, &labels, ui, &issue.key);
    detail.local_labels.append(&chips);
    *ui.local_label_chips.borrow_mut() = chips;

    // Development and linked PRs stay above the ticket properties.
    // issue_detail::render clears old children, so reinsert the persistent panel.
    if let Some(hero) = ui.detail_box.first_child() {
        ui.detail_box.insert_child_after(ui.development.widget(), Some(&hero));
        ui.detail_box.insert_child_after(ui.pull_requests.widget(), Some(ui.development.widget()));
    }
    *ui.image_slots.borrow_mut() = detail.images;
    *ui.comments_box.borrow_mut() = detail.comments;
    *ui.children_box.borrow_mut() = detail.children;
    *ui.linked_issues_box.borrow_mut() = detail.linked_issues;
}

fn request_issue_comments(ui: &Ui, account: Option<Credentials>, generation: u64, key: &str) {
    let request = ui.comments_request.get().wrapping_add(1);
    ui.comments_request.set(request);
    issue_detail::show_comments_loading(&ui.comments_box.borrow());
    let Some(account) = account else {
        issue_detail::show_comments_error(&ui.comments_box.borrow(), "No Jira account");
        return;
    };
    let events = ui.events.clone();
    let key = key.to_owned();
    thread::spawn(move || {
        let result = JiraClient::new(account)
            .and_then(|client| client.issue_comments(&key))
            .map_err(|error| error.to_string());
        let _ = events.send(Event::CommentsLoaded(generation, request, key, result));
    });
}

fn request_issue_children(ui: &Ui, account: Option<Credentials>, generation: u64, key: &str) {
    let request = ui.children_request.get().wrapping_add(1);
    ui.children_request.set(request);
    let Some(account) = account else { return };
    // Load native links independently so a slow child query cannot delay them.
    let link_account = account.clone();
    let link_events = ui.events.clone();
    let link_key = key.to_owned();
    thread::spawn(move || {
        let result = JiraClient::new(link_account)
            .and_then(|client| client.linked_issues(&link_key))
            .map_err(|error| error.to_string());
        let _ = link_events.send(Event::LinkedIssuesLoaded(generation, request, link_key, result));
    });
    let events = ui.events.clone();
    let key = key.to_owned();
    thread::spawn(move || {
        let result = JiraClient::new(account)
            .and_then(|client| client.child_issues(&key))
            .map_err(|error| error.to_string());
        let _ = events.send(Event::ChildrenLoaded(generation, request, key, result));
    });
}

/// Shared selection behavior for board cards and pinned issues.
fn connect_issue_open(
    button: &gtk::Button,
    issue: &Issue,
    ui: &Ui,
    _base_url: &str,
    _account: Option<&Credentials>,
    _generation: u64,
) {
    let ui = ui.clone();
    let issue = issue.clone();
    button.connect_clicked(move |button| open_issue(&ui, &issue, Some(button)));
}

fn activity_indicator(action: &str) -> gtk::Image {
    let icon = gtk::Image::from_icon_name("document-open-recent-symbolic");
    icon.add_css_class("ticket-activity-icon");
    icon.set_valign(gtk::Align::Center);
    icon.set_tooltip_text(Some(&format!("Your activity · {action}")));
    icon
}

fn pinned_issue_tile(
    issue: &Issue,
    ui: &Ui,
    base_url: &str,
    account: Option<&Credentials>,
    generation: u64,
    activity: &HashMap<String, String>,
) -> gtk::Box {
    // Separate action controls, not a second full-sized issue card or an Overlay:
    // the text stays aligned and the entire row has a predictable height.
    let tile = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    tile.add_css_class("pinned-ticket");
    tile.set_size_request(272, 44);
    tile.set_hexpand(false);
    tile.set_vexpand(false);
    tile.set_valign(gtk::Align::Center);

    let open = gtk::Button::new();
    open.add_css_class("flat");
    open.add_css_class("pinned-ticket-open");
    open.set_hexpand(true);
    open.set_tooltip_text(Some(&format!("{} · {}", issue.key, issue.summary)));

    let row = gtk::Box::new(gtk::Orientation::Horizontal, 7);
    row.set_hexpand(true);
    let key = gtk::Label::new(Some(&issue.key));
    key.add_css_class("pinned-ticket-key");
    key.set_xalign(0.0);
    row.append(&key);
    if let Some(action) = activity.get(&issue.key) {
        row.append(&activity_indicator(action));
    }
    let summary = gtk::Label::new(Some(&issue.summary));
    summary.add_css_class("pinned-ticket-summary");
    summary.set_xalign(0.0);
    summary.set_hexpand(true);
    summary.set_single_line_mode(true);
    summary.set_ellipsize(gtk::pango::EllipsizeMode::End);
    summary.set_max_width_chars(24);
    row.append(&summary);
    open.set_child(Some(&row));

    if ui.selected_issue.borrow().as_deref() == Some(issue.key.as_str())
        && ui.selected_button.borrow().is_none()
    {
        open.add_css_class("selected-issue");
        *ui.selected_button.borrow_mut() = Some(open.clone());
    }
    connect_issue_open(&open, issue, ui, base_url, account, generation);
    tile.append(&open);

    let unpin = gtk::Button::from_icon_name("view-pin-symbolic");
    unpin.add_css_class("flat");
    unpin.add_css_class("ticket-pin");
    unpin.add_css_class("pinned-ticket-unpin");
    unpin.set_valign(gtk::Align::Center);
    style_pin_button(&unpin, true);
    {
        let ui = ui.clone();
        let issue = issue.clone();
        unpin.connect_clicked(move |_| toggle_pinned_issue(&ui, &issue));
    }
    tile.append(&unpin);
    tile
}

fn request_transitions(
    actions: &gtk::Box,
    request_counter: &Cell<u64>,
    events: &Sender<Event>,
    account: Option<Credentials>,
    generation: u64,
    key: &str,
) {
    let request = request_counter.get().wrapping_add(1);
    request_counter.set(request);
    actions.set_visible(true);
    actions.set_sensitive(true);
    clear_box(actions);
    let loading = gtk::Label::new(Some("Loading workflow actions…"));
    loading.add_css_class("dim-label");
    loading.set_xalign(0.0);
    actions.append(&loading);
    let Some(account) = account else { return };
    let key = key.to_owned();
    let events = events.clone();
    thread::spawn(move || {
        let result = JiraClient::new(account)
            .and_then(|client| client.issue_transitions(&key))
            .map_err(|err| err.to_string());
        let _ = events.send(Event::TransitionsLoaded(generation, request, key, result));
    });
}

fn load_issue_images(events: &Sender<Event>, account: Credentials, issue: &Issue, generation: u64) {
    load_attachment_images(events, account, &issue.key, generation, issue.attachments.clone());
}

fn load_attachment_images(
    events: &Sender<Event>,
    account: Credentials,
    key: &str,
    generation: u64,
    attachments: Vec<Attachment>,
) {
    let attachments: Vec<_> = attachments.into_iter()
        .filter(|attachment| attachment.is_image() && !attachment.content_url.is_empty())
        .collect();
    if attachments.is_empty() { return; }
    let events = events.clone();
    let key = key.to_owned();
    thread::spawn(move || {
        let Ok(client) = JiraClient::new(account) else { return };
        for attachment in attachments {
            let result = client.image_bytes(&attachment).map_err(|err| err.to_string());
            let _ = events.send(Event::ImageLoaded(
                generation, key.clone(), attachment.id, result
            ));
        }
    });
}

fn set_busy(ui: &Ui, state: &Rc<RefCell<State>>, busy: bool) {
    state.borrow_mut().busy = busy;
    ui.refresh_button.set_sensitive(!busy);
    ui.disconnect_button.set_sensitive(!busy);
    if busy {
        ui.spinner.set_visible(true);
        ui.spinner.start();
    } else {
        ui.spinner.stop();
        ui.spinner.set_visible(false);
    }
}

fn show_loading(container: &gtk::Box) {
    clear_box(container);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    content.set_hexpand(true);
    content.set_vexpand(true);
    content.set_halign(gtk::Align::Center);
    content.set_valign(gtk::Align::Center);

    let spinner = gtk::Spinner::new();
    spinner.set_size_request(32, 32);
    spinner.set_halign(gtk::Align::Center);
    spinner.start();
    content.append(&spinner);

    let title = gtk::Label::new(Some("Loading board…"));
    title.add_css_class("title-3");
    content.append(&title);

    let description = gtk::Label::new(Some("Fetching issues from Jira"));
    description.add_css_class("dim-label");
    content.append(&description);

    container.append(&content);
}

fn show_empty(container: &gtk::Box, title: &str, description: &str) {
    clear_box(container);
    let message = adw::StatusPage::builder()
        .icon_name("view-list-symbolic")
        .title(title)
        .description(description)
        .build();
    message.set_hexpand(true);
    message.set_vexpand(true);
    container.append(&message);
}

fn clear_box(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn show_error(ui: &Ui, error: &str) {
    ui.toast.add_toast(adw::Toast::new(error));
}

#[cfg(test)]
mod workflow_context_tests {
    use super::*;

    #[test]
    fn requires_a_workflow_containing_the_issue_status() {
        assert!(resolve_workflow_context(&[], "ART", "3", "Bug").is_none());
    }

    #[test]
    fn chooses_only_the_workflow_matching_the_issue_type() {
        let mut graph = crate::jira::WorkflowGraph::default();
        graph.status_ids.insert("3".into());
        graph.issue_types.insert("Task".into());
        let status = ProjectStatus {
            project_key: "ART".into(),
            id: "3".into(),
            name: "In Progress".into(),
            category: Some(StatusCategory::InProgress),
            workflow_order: None,
            workflows: vec![std::sync::Arc::new(graph)],
        };
        assert!(resolve_workflow_context(&[status], "ART", "3", "Bug").is_none());
    }
}

#[cfg(test)]
mod detail_layout_tests {
    use super::*;
    use std::time::{Duration, Instant};

    // Exercise GTK's real size allocation, including the hidden pane and
    // separator. Pure math tests cannot catch GTK's position adjustments.
    #[gtk::test]
    fn inspector_width_survives_hiding_and_reopening() {
        let window = gtk::Window::new();
        window.set_default_size(1440, 750);
        let split = gtk::Paned::new(gtk::Orientation::Horizontal);
        split.set_resize_start_child(true);
        split.set_resize_end_child(false);
        split.set_shrink_start_child(true);
        split.set_shrink_end_child(true);
        let board = gtk::Box::new(gtk::Orientation::Vertical, 0);
        board.set_width_request(300);
        let detail = gtk::Box::new(gtk::Orientation::Vertical, 0);
        detail.set_width_request(390);
        detail.set_visible(false);
        split.set_start_child(Some(&board));
        split.set_end_child(Some(&detail));
        window.set_child(Some(&split));
        window.present();

        let context = glib::MainContext::default();
        let advance = || {
            // A frame source can remain perpetually ready; never drain the
            // context indefinitely in a test helper.
            for _ in 0..16 {
                if !context.pending() { break; }
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(16));
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while split.width() < 900 && Instant::now() < deadline {
            advance();
        }
        assert!(
            split.width() >= 900,
            "GTK did not allocate the test window (window={}, split={})",
            window.width(), split.width()
        );

        for _ in 0..2 {
            detail.set_visible(true);
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                restore_detail_width(&split, &detail, 620);
                advance();
                if (detail.width() - 620).abs() <= 2 {
                    break;
                }
            }
            assert!(
                (detail.width() - 620).abs() <= 2,
                "GTK inspector should be 620 px, got {}",
                detail.width()
            );
            detail.set_visible(false);
            advance();
            advance();
        }
        window.close();
    }
}

#[cfg(test)]
mod workflow_error_tests {
    use super::*;

    #[test]
    fn shows_editor_for_server_validation_only_with_editable_metadata() {
        let error = TransitionFailure {
            message: "Please fill impact assessment".into(),
            worklog_recorded: false,
            validation_failed: true,
            field_keys: vec![],
        };
        let transition = IssueTransition {
            id: "121".into(), name: "Review".into(),
            to_name: "In Review".into(), to_id: "10".into(), to_category: None,
            is_global: None, opsbar_sequence: None,
            fields: vec![], edit_fields: vec![],
        };
        assert!(!transition_error_needs_input(&error, &transition));
        let field = crate::jira::TransitionField {
            id: "customfield_10135".into(), name: "Impact Assessment".into(),
            schema_type: "string".into(), item_type: String::new(),
            custom_type: String::new(), required: false, choices: vec![],
        };
        let editable = IssueTransition { fields: vec![field], ..transition };
        assert!(transition_error_needs_input(&error, &editable));
        assert!(!transition_error_needs_input(
            &TransitionFailure { validation_failed: false, ..error },
            &editable,
        ));
    }

}

#[cfg(test)]
mod scope_tests {
    use super::*;

    fn issue(key: &str, status_id: &str, summary: &str) -> Issue {
        Issue {
            key: key.into(),
            project_key: "ART".into(),
            summary: summary.into(),
            status: format!("Status {status_id}"),
            status_id: status_id.into(),
            status_category: None,
            kind: String::new(),
            priority: String::new(),
            fix_versions: Vec::new(),
            affects_versions: Vec::new(),
            assignee: String::new(),
            updated: String::new(),
            description: String::new(),
            description_doc: None,
            attachments: Vec::new(),
            is_epic: false,
            epic: None,
            parent: None,
        }
    }

    fn board_settings() -> BoardSettings {
        BoardSettings {
            projects: vec!["ART".into()],
            columns: ["Open", "Review", "Done"].iter().enumerate().map(|(i, title)| {
                preferences::Column {
                    title: (*title).into(),
                    statuses: vec![preferences::StatusRef {
                        project_key: "ART".into(),
                        status_id: (i + 1).to_string(),
                    }],
                }
            }).collect(),
            ..BoardSettings::default()
        }
    }

    #[test]
    fn hides_zero_issue_columns_but_keeps_their_configuration() {
        let settings = board_settings();
        let issues = vec![
            issue("ART-1", "1", "Relevant issue"),
            issue("ART-2", "3", "Completed issue"),
        ];
        let groups = visible_board_groups(&settings, &issues, "");
        assert_eq!(
            groups.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
            vec!["Open", "Done"],
        );
        assert_eq!(settings.columns.len(), 3);
    }

    #[test]
    fn custom_column_named_other_does_not_absorb_unmapped_tickets() {
        let mut settings = board_settings();
        settings.columns.push(preferences::Column {
            title: "Other".into(),
            statuses: vec![preferences::StatusRef {
                project_key: "ART".into(), status_id: "9".into(),
            }],
        });
        let issues = [
            issue("ART-9", "9", "Explicitly mapped to Other"),
            issue("ART-404", "404", "Unmapped issue"),
        ];
        let groups = visible_board_groups(&settings, &issues, "");
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "Other");
        assert_eq!(groups[1].0, "Unmapped");
        assert_eq!(groups[0].1.iter().map(|issue| issue.key.as_str())
            .collect::<Vec<_>>(), vec!["ART-9"]);
        assert_eq!(groups[1].1.iter().map(|issue| issue.key.as_str())
            .collect::<Vec<_>>(), vec!["ART-404"]);
    }

    #[test]
    fn hides_columns_that_become_empty_after_search_or_scope_filter() {
        let settings = board_settings();
        // The issues slice already represents the server-filtered Mine/Unassigned/All scope.
        let issues = vec![
            issue("ART-1", "1", "Relevant issue"),
            issue("ART-2", "3", "Completed issue"),
        ];
        let groups = visible_board_groups(&settings, &issues, "Relevant");
        assert_eq!(
            groups.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
            vec!["Open"],
        );
        assert!(visible_board_groups(&settings, &issues, "no matches").is_empty());
        assert!(visible_board_groups(&settings, &[], "").is_empty());
    }

    #[test]
    fn keeps_other_column_only_when_unmapped_issues_exist() {
        let settings = board_settings();
        let issues = vec![issue("ART-404", "other", "Unmapped")];
        let groups = visible_board_groups(&settings, &issues, "");
        assert_eq!(
            groups.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
            vec!["Other"],
        );
    }

    #[test]
    fn epic_cards_are_hidden_but_children_keep_their_place() {
        let settings = board_settings();
        let mut epic = issue("ART-1", "1", "Improve questionnaire");
        epic.kind = "Epic".into();
        epic.is_epic = true;
        let mut bug = issue("ART-2", "1", "Fix validation");
        bug.epic = Some(crate::jira::Epic {
            key: "ART-1".into(),
            summary: epic.summary.clone(),
        });
        let issues = [epic, bug];
        let groups = visible_board_groups(&settings, &issues, "");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].1.len(), 1);
        assert_eq!(groups[0].1[0].key, "ART-2");
    }

    #[test]
    fn searches_issues_by_local_label() {
        let mut settings = board_settings();
        settings.add_local_label("ART-2", "requested more info");
        let issues = [issue("ART-1", "1", "First issue"), issue("ART-2", "1", "Second issue")];
        let matches = visible_board_groups(&settings, &issues, "MORE INFO");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].1.len(), 1);
        assert_eq!(matches[0].1[0].key, "ART-2");
    }

    #[test]
    fn searches_issues_by_epic_title_or_key() {
        let settings = board_settings();
        let mut bug = issue("ART-2", "1", "Fix validation");
        bug.epic = Some(crate::jira::Epic {
            key: "ART-1".into(),
            summary: "Questionnaire redesign".into(),
        });
        let issues = [bug];
        assert_eq!(visible_board_groups(&settings, &issues, "redesign").len(), 1);
        assert_eq!(visible_board_groups(&settings, &issues, "ART-1").len(), 1);
        assert!(visible_board_groups(&settings, &issues, "different").is_empty());
    }

    #[test]
    fn project_filter_keeps_only_the_selected_project_and_hides_empty_columns() {
        let art = issue("ART-1", "1", "Work for ART");
        let mut afb = issue("AFB-2", "2", "Work for AFB");
        afb.project_key = "AFB".into();
        let issues = [art, afb];
        let mut groups = vec![
            ("Open".into(), vec![&issues[0]]),
            ("Review".into(), vec![&issues[1]]),
        ];
        filter_project_groups(&mut groups, Some("AFB"));
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "Review");
        assert_eq!(groups[0].1[0].key, "AFB-2");

        filter_project_groups(&mut groups, None);
        assert_eq!(groups.len(), 1);
    }

    #[gtk::test]
    fn epic_card_link_opens_inside_the_app() {
        let (events, receiver) = mpsc::channel();
        let label = gtk::Label::new(None);
        let url = "https://jira.example.com/browse/ART-123";
        label.set_markup(&format!("<a href=\"{url}\">Epic name</a>"));
        connect_epic_card_navigation(&label, "ART-123", &events);

        let handled = label.emit_by_name::<bool>("activate-link", &[&url]);
        assert!(handled, "GTK's default browser opener must be suppressed");
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::OpenLinkedIssue(key)) if key == "ART-123",
        ));
    }

    #[test]
    fn column_colors_follow_visible_order_and_cycle_after_five() {
        let tones: Vec<_> = (0..8).map(column_tone_index).collect();
        assert_eq!(tones, vec![0, 1, 2, 3, 4, 0, 1, 2]);
        assert!(tones.windows(2).all(|pair| pair[0] != pair[1]));
    }

    #[test]
    fn caches_are_isolated_by_scope_sprint_and_projects() {
        let mut state = State::default();
        state.settings.projects = vec!["ART".into()];
        let mine = state.board_key();
        state.cache_board(mine.clone(), &BoardData {
            statuses: Vec::new(),
            issues: vec![issue("ART-1", "1", "Mine")],
            pinned_issues: Vec::new(),
            pinned_error: None,
        });
        assert_eq!(state.cached_board(&mine).unwrap().issues[0].key, "ART-1");

        state.issue_scope = IssueScope::Unassigned;
        let unassigned = state.board_key();
        assert!(state.cached_board(&unassigned).is_none());
        // The workflow statuses remain reusable across issue scopes.
        assert!(state.status_cache.contains_key(&unassigned.projects));

        state.active_sprint_only = true;
        assert!(state.cached_board(&state.board_key()).is_none());
        state.issue_scope = IssueScope::Mine;
        assert!(state.cached_board(&state.board_key()).is_none());

        state.active_sprint_only = false;
        assert_eq!(state.cached_board(&state.board_key()).unwrap().issues.len(), 1);
        state.settings.projects = vec!["AFB".into()];
        assert!(state.cached_board(&state.board_key()).is_none());
        state.clear_board_cache();
        assert!(state.issue_cache.is_empty());
        assert!(state.status_cache.is_empty());
        assert!(state.loading_boards.is_empty());
    }

    #[test]
    fn pinned_issues_ignore_board_search_scope_and_project_selection() {
        let mut settings = board_settings();
        settings.pinned_issues = vec!["AFB-2".into(), "ART-1".into()];
        let board_issues = vec![issue("ART-1", "1", "Mine")];
        let mut off_board = issue("AFB-2", "2", "Assigned to someone else");
        off_board.project_key = "AFB".into();
        let loaded_pins = vec![off_board];
        assert_eq!(
            pinned_issue_refs(&settings, &board_issues, &loaded_pins)
                .iter().map(|issue| issue.key.as_str()).collect::<Vec<_>>(),
            vec!["AFB-2", "ART-1"]
        );
        assert!(visible_board_groups(&settings, &board_issues, "no match").is_empty());
    }

    #[test]
    fn pinned_epic_does_not_become_a_ticket_card() {
        let mut settings = board_settings();
        settings.pinned_issues = vec!["ART-1".into()];
        let mut epic = issue("ART-1", "1", "Parent");
        epic.is_epic = true;
        assert!(pinned_issue_refs(&settings, &[], &[epic]).is_empty());
    }

    #[test]
    fn splitter_clicks_are_distinguished_from_clicks_in_panels() {
        assert!(pointer_on_detail_splitter(600.0, 600));
        assert!(pointer_on_detail_splitter(584.0, 600));
        assert!(!pointer_on_detail_splitter(580.0, 600));
        assert!(!pointer_on_detail_splitter(750.0, 600));
    }

    #[test]
    fn restored_detail_width_accounts_for_separator_and_small_windows() {
        // 1240 wide paned, 6 px separator, 540 px detail => start pane 694.
        assert_eq!(detail_split_position(1240, 6, 540), Some(694));
        // A large user preference must survive without the previous 1000 px cap.
        assert_eq!(detail_split_position(1800, 6, 1180), Some(614));
        // Keep a 300 px board even if the requested detail width is huge.
        assert_eq!(detail_split_position(900, 6, 1180), Some(300));
        // Never restore from a zero/unallocated GTK widget.
        assert_eq!(detail_split_position(0, 6, 540), None);
    }

    #[test]
    fn two_finger_horizontal_scroll_navigates_only_at_end() {
        let mut swipe = IssueSwipe::default();
        swipe.begin();
        swipe.update(40.0, 4.0, true);
        swipe.update(46.0, 6.0, true);
        assert_eq!(swipe.finish(), Some(true)); // right: Back
        assert_eq!(swipe.finish(), None); // cannot navigate twice

        swipe.begin();
        swipe.update(-95.0, 0.0, true);
        assert_eq!(swipe.finish(), Some(false)); // left: Forward
    }

    #[test]
    fn swipe_ignores_vertical_diagonal_short_and_wheel_scrolls() {
        let mut swipe = IssueSwipe::default();
        swipe.begin();
        swipe.update(120.0, 100.0, true);
        assert_eq!(swipe.finish(), None); // predominantly vertical

        swipe.begin();
        swipe.update(45.0, 0.0, true);
        assert_eq!(swipe.finish(), None); // not an intentional swipe

        swipe.begin();
        swipe.update(200.0, 0.0, false);
        assert_eq!(swipe.finish(), None); // mouse wheel units

        swipe.update(200.0, 0.0, true);
        assert_eq!(swipe.finish(), None); // no scroll-begin
    }

    #[test]
    fn new_touchpad_gesture_resets_previous_incomplete_scroll() {
        let mut swipe = IssueSwipe::default();
        swipe.begin();
        swipe.update(60.0, 0.0, true);
        swipe.begin();
        swipe.update(25.0, 0.0, true);
        assert_eq!(swipe.finish(), None);
    }

    #[test]
    fn extra_mouse_buttons_map_to_browser_navigation() {
        assert_eq!(mouse_history_direction(8), Some(true));
        assert_eq!(mouse_history_direction(9), Some(false));
        // Ordinary mouse clicks, wheel and unknown buttons are not navigation.
        for button in [0, 1, 2, 3, 4, 5, 6, 7, 10, 11] {
            assert_eq!(mouse_history_direction(button), None);
        }
    }

    #[test]
    fn issue_history_moves_back_forward_without_extra_entries() {
        let mut history = IssueHistory::default();
        assert!(!history.can_go_back());
        assert!(!history.can_go_forward());
        history.visit(&issue("ART-1", "1", "First"));
        history.visit(&issue("AFB-2", "2", "Second"));
        history.visit(&issue("ART-3", "3", "Third"));
        assert_eq!(history.back().unwrap().key, "AFB-2");
        assert_eq!(history.back().unwrap().key, "ART-1");
        assert!(!history.can_go_back());
        assert_eq!(history.forward().unwrap().key, "AFB-2");
        history.visit(&issue("AFB-2", "2", "Updated"));
        assert_eq!(history.entries.len(), 3);
        assert_eq!(history.forward().unwrap().key, "ART-3");
        assert!(!history.can_go_forward());
    }

    #[test]
    fn opening_after_back_discards_forward_history() {
        let mut history = IssueHistory::default();
        history.visit(&issue("ART-1", "1", "First"));
        history.visit(&issue("ART-2", "1", "Second"));
        history.visit(&issue("ART-3", "1", "Third"));
        assert_eq!(history.back().unwrap().key, "ART-2");
        history.visit(&issue("ART-4", "1", "Fourth"));
        assert_eq!(history.entries.iter().map(|issue| issue.key.as_str()).collect::<Vec<_>>(),
            vec!["ART-1", "ART-2", "ART-4"]);
        assert!(!history.can_go_forward());
        assert_eq!(history.back().unwrap().key, "ART-2");
        assert_eq!(history.forward().unwrap().key, "ART-4");
    }

    #[test]
    fn history_keeps_full_issues_and_updates_transition_status() {
        let mut history = IssueHistory::default();
        history.visit(&issue("ART-1", "1", "Older"));
        history.visit(&issue("ART-2", "2", "Later"));
        history.update_status("ART-1", "Done", "3", Some(StatusCategory::Done));
        let restored = history.back().unwrap();
        assert_eq!(restored.summary, "Older");
        assert_eq!(restored.status, "Done");
        assert_eq!(restored.status_id, "3");
        assert_eq!(restored.status_category, Some(StatusCategory::Done));
    }

    #[test]
    fn history_limit_retains_recent_navigation() {
        let mut history = IssueHistory::default();
        for id in 0..ISSUE_HISTORY_LIMIT + 1 {
            history.visit(&issue(&format!("ART-{id}"), "1", ""));
        }
        assert_eq!(history.entries.len(), ISSUE_HISTORY_LIMIT);
        assert_eq!(history.entries.first().unwrap().key, "ART-1");
        assert!(!history.can_go_forward());
    }

    #[test]
    fn command_palette_supports_both_shortcuts_without_stealing_other_keys() {
        use gtk::gdk::{Key, ModifierType as M};

        assert!(is_command_palette_shortcut(Key::k, M::CONTROL_MASK));
        assert!(is_command_palette_shortcut(Key::K, M::CONTROL_MASK));
        assert!(is_command_palette_shortcut(Key::P, M::CONTROL_MASK | M::SHIFT_MASK));
        assert!(is_command_palette_shortcut(Key::p, M::CONTROL_MASK | M::SHIFT_MASK));

        for (key, modifiers) in [
            (Key::p, M::CONTROL_MASK),
            (Key::k, M::CONTROL_MASK | M::SHIFT_MASK),
            (Key::P, M::SHIFT_MASK),
            (Key::k, M::empty()),
            (Key::k, M::CONTROL_MASK | M::ALT_MASK),
            (Key::P, M::CONTROL_MASK | M::SHIFT_MASK | M::SUPER_MASK),
        ] {
            assert!(!is_command_palette_shortcut(key, modifiers));
        }
    }

    #[test]
    fn window_controls_stay_in_tab_strip_until_last_extra_tab_closes() {
        assert_eq!(window_controls_visibility(1, false), (true, false, false));
        assert_eq!(window_controls_visibility(1, true), (false, true, false));
        for pages in [2, 3, 10] {
            for detail_visible in [false, true] {
                assert_eq!(window_controls_visibility(pages, detail_visible), (false, false, true));
            }
        }
    }

    #[test]
    fn board_scope_uses_server_side_jql() {
        assert_eq!(IssueScope::Mine.jql(), Some("assignee = currentUser()"));
        assert_eq!(IssueScope::Unassigned.jql(), Some("assignee IS EMPTY"));
        assert_eq!(IssueScope::All.jql(), None);
    }
}
