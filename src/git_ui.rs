//! Ticket-focused Git worktree dialog. Git fetch/setup work on background threads.
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::Duration,
};
use adw::prelude::*;
use gtk::glib;
use crate::{
    codex,
    codex_ui,
    git::{self, CreateWorktree, Worktree},
    issue_detail,
    jira::{Credentials, Issue},
    preferences::{self, GitRepository, GitSettings},
};

fn label(text: &str) -> gtk::Label {
    let item = gtk::Label::new(Some(text));
    item.set_xalign(0.0);
    item.set_wrap(true);
    item
}

fn field(name: &str, child: &impl IsA<gtk::Widget>) -> gtk::Box {
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 5);
    let caption = label(name);
    caption.add_css_class("dim-label");
    box_.append(&caption);
    box_.append(child);
    box_
}

fn set_choices(dropdown: &gtk::DropDown, labels: &[String], selected: usize) {
    let values: Vec<&str> = labels.iter().map(String::as_str).collect();
    let model = gtk::StringList::new(&values);
    dropdown.set_model(Some(&model));
    if !labels.is_empty() {
        dropdown.set_selected(selected.min(labels.len() - 1) as u32);
    }
}

fn selected_text(dropdown: &gtk::DropDown) -> Option<String> {
    dropdown.selected_item()
        .and_then(|item| item.downcast::<gtk::StringObject>().ok())
        .map(|item| item.string().to_string())
}

fn selected_index(dropdown: &gtk::DropDown) -> Option<usize> {
    (dropdown.selected() != u32::MAX).then_some(dropdown.selected() as usize)
}

fn report(info: &gtk::Label, message: &str) {
    info.set_text(message);
    info.set_tooltip_text(Some(message));
    info.set_visible(!message.is_empty());
}

fn poll<T: 'static>(receiver: Receiver<T>, done: impl Fn(T) + 'static) {
    glib::timeout_add_local(Duration::from_millis(100), move || {
        match receiver.try_recv() {
            Ok(value) => {
                done(value);
                glib::ControlFlow::Break
            }
            Err(TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(TryRecvError::Disconnected) => glib::ControlFlow::Break,
        }
    });
}

pub(crate) fn expand_home(path: &str) -> PathBuf {
    if path == "~" {
        return std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

pub(crate) fn suggested_setup(path: &Path) -> &'static str {
    if path.join("pnpm-lock.yaml").exists() { "pnpm install" }
    else if path.join("yarn.lock").exists() { "yarn install" }
    else if path.join("bun.lock").exists() || path.join("bun.lockb").exists() { "bun install" }
    else if path.join("package-lock.json").exists() { "npm install" }
    else { "" }
}

fn register_repository(settings: &Rc<RefCell<GitSettings>>, path: PathBuf) -> Result<(), String> {
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    if !git::is_repository(&path) { return Err("Selected directory is not a Git repository".into()); }
    let name = path.file_name().map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty()).ok_or("Invalid repository name")?;
    if name == "." || name == ".." { return Err("Invalid repository name".into()); }
    let path = path.to_string_lossy().to_string();
    let mut new = settings.borrow().clone();
    if new.repositories.iter().any(|repo| repo.name == name && repo.path != path) {
        return Err(format!("Another registered repository is already called {name}. Rename it first."))
    }
    new.register(GitRepository { name, path, setup: String::new() });
    preferences::save_git(&new).map_err(|e| e.to_string())?;
    *settings.borrow_mut() = new;
    Ok(())
}

struct View {
    dialog: gtk::Window,
    settings: Rc<RefCell<GitSettings>>,
    site: String,
    key: String,
    codex_mode: codex::CodexMode,
    suggested_branch: String,
    repository: gtk::DropDown,
    base: gtk::DropDown,
    cleanup_target: gtk::DropDown,
    cleanup_summary: gtk::Label,
    cleanup_choices: gtk::Box,
    cleanup_change: gtk::Button,
    manual_remove: gtk::Button,
    branch: gtk::Entry,
    root: gtk::Entry,
    root_field: gtk::Box,
    editor: gtk::DropDown,
    codex_instructions: gtk::TextView,
    codex_yolo: gtk::CheckButton,
    setup: gtk::Entry,
    run_setup: gtk::CheckButton,
    fetch: gtk::CheckButton,
    summary: gtk::Label,
    path: gtk::Label,
    existing_branch: gtk::Label,
    existing_box: gtk::Box,
    new_box: gtk::Box,
    tree_picker: gtk::DropDown,
    trees: Rc<RefCell<Vec<Worktree>>>,
    more: gtk::MenuButton,
    info: gtk::Label,
    log: gtk::TextView,
    log_scroller: gtk::ScrolledWindow,
    create: gtk::Button,
    open: gtk::Button,
    codex: gtk::Button,
    retry: gtk::Button,
    terminal: gtk::Button,
    remove: gtk::Button,
    archive_box: gtk::Box,
    archive_picker: gtk::DropDown,
    archive_restore: gtk::Button,
    active_tree: Rc<RefCell<Option<Worktree>>>,
}

impl View {
    fn show_log(&self, content: &str) {
        self.log.buffer().set_text(content);
        self.log_scroller.set_visible(!content.is_empty());
    }

    fn selected(&self) -> Option<GitRepository> {
        let index = selected_index(&self.repository)?;
        self.settings.borrow().repositories.get(index).cloned()
    }

    fn reload_repositories(&self, preference: Option<usize>) {
        let names: Vec<String> = self.settings.borrow().repositories.iter()
            .map(|repo| repo.name.clone()).collect();
        set_choices(&self.repository, &names, preference.unwrap_or(0));
        if names.is_empty() { self.refresh(); }
    }

    fn refresh(&self) {
        let Some(repo) = self.selected() else {
            self.create.set_sensitive(false);
            self.archive_box.set_visible(false);
            self.new_box.set_visible(false);
            self.existing_box.set_visible(false);
            self.root_field.set_visible(false);
            self.open.set_visible(false);
            self.terminal.set_visible(false);
            self.codex.set_visible(false);
            self.more.set_visible(false);
            self.summary.set_text("Add a local Git repository to get started.");
            self.summary.set_visible(true);
            *self.active_tree.borrow_mut() = None;
            return;
        };
        let path = Path::new(&repo.path);
        let bases = git::available_bases(path).unwrap_or_default();
        let recommended = git::recommended_base(path);
        let index = bases.iter().position(|b| b == &recommended).unwrap_or(0);
        set_choices(&self.base, &bases, index);

        let found = git::matching_worktrees(path, &self.key).unwrap_or_default();
        *self.trees.borrow_mut() = found.clone();
        let names: Vec<String> = found.iter().map(|tree|
            tree.branch.as_deref().unwrap_or("Detached HEAD").to_owned()).collect();
        set_choices(&self.tree_picker, &names, 0);
        self.tree_picker.set_visible(found.len() > 1);

        if found.is_empty() {
            *self.active_tree.borrow_mut() = None;
            let existing = git::matching_branches(path, &self.key).unwrap_or_default();
            if let Some(branch) = existing.first() {
                self.branch.set_text(branch);
                self.summary.set_text("Existing branch · a new worktree will check it out");
            } else {
                self.branch.set_text(&self.suggested_branch);
                self.summary.set_text("");
            }
            self.summary.set_visible(!existing.is_empty());
            self.new_box.set_visible(true);
            self.existing_box.set_visible(false);
            self.root_field.set_visible(true);
            self.create.set_visible(true);
            self.create.set_sensitive(true);
            self.open.set_visible(false);
            self.terminal.set_visible(false);
            self.codex.set_visible(false);
            self.more.set_visible(false);
            self.update_path();
        } else {
            self.choose_tree();
        }
        self.setup.set_text(if repo.setup.is_empty() {
            suggested_setup(path)
        } else { &repo.setup });
        // An auto-detected setup command must be opted into by the user.
        self.run_setup.set_active(!repo.setup.trim().is_empty());
        self.refresh_archives();
    }

    fn choose_tree(&self) {
        let tree = selected_index(&self.tree_picker)
            .and_then(|index| self.trees.borrow().get(index).cloned())
            .or_else(|| self.trees.borrow().first().cloned());
        *self.active_tree.borrow_mut() = tree.clone();
        let Some(tree) = tree else { return; };
        self.existing_branch.set_text(tree.branch.as_deref().unwrap_or("Detached HEAD"));
        let repo = self.selected();
        if let (Some(repo), Some(branch)) = (repo, tree.branch.as_deref()) {
            let path = Path::new(&repo.path);
            let origin = self.settings.borrow().worktree_origin(
                &repo.path, &tree.path.to_string_lossy(), branch,
            ).map(str::to_owned);
            let suggestion = git::suggested_merge_target(path, branch, origin.as_deref());
            let bases: Vec<String> = git::available_bases(path).unwrap_or_default()
                .into_iter()
                .filter(|base| base != "HEAD" && base != branch).collect();
            let selected = suggestion.as_ref()
                .and_then(|target| bases.iter().position(|b| b == &target.name))
                .unwrap_or(0);
            set_choices(&self.cleanup_target, &bases, selected);
            if suggestion.is_none() {
                self.cleanup_target.set_selected(u32::MAX);
            }
            if let Some(target) = suggestion {
                self.cleanup_summary.set_text(&format!(
                    "Verify merged into: {} ({})", target.name, target.source
                ));
            } else {
                self.cleanup_summary.set_text("Verify merged into: Choose target");
            }
            self.cleanup_change.set_sensitive(!bases.is_empty());
        }
        self.cleanup_choices.set_visible(false);
        self.cleanup_change.set_label("Change");
        self.manual_remove.set_visible(false);
        let status = git::status(&tree.path);
        let changes = status.as_ref().ok().map(|value| !value.is_empty());
        let codex_mode = self.codex_mode.for_changes(changes);
        self.codex.set_label(codex_mode.label());
        self.codex.set_tooltip_text(Some(codex_mode.tooltip()));
        self.summary.remove_css_class("git-status-clean");
        self.summary.remove_css_class("git-status-dirty");
        let message = match status {
            Ok(ref value) if value.is_empty() => {
                self.summary.add_css_class("git-status-clean");
                "Clean worktree"
            }
            Ok(_) => {
                self.summary.add_css_class("git-status-dirty");
                "Uncommitted changes"
            }
            Err(_) => "Git status unavailable",
        };
        self.summary.set_text(message);
        self.summary.set_visible(true);
        self.path.set_text(&tree.path.to_string_lossy());
        self.path.set_tooltip_text(Some(&tree.path.to_string_lossy()));
        self.new_box.set_visible(false);
        self.existing_box.set_visible(true);
        self.root_field.set_visible(false);
        self.create.set_visible(false);
        self.open.set_visible(true);
        self.terminal.set_visible(true);
        self.codex.set_visible(true);
        self.more.set_visible(true);
        self.archive_restore.set_sensitive(true);
    }

    fn update_path(&self) {
        if self.active_tree.borrow().is_some() { return; }
        let Some(repo) = self.selected() else { return; };
        let root = expand_home(&self.root.text());
        let dest = root.join(repo.name).join(&self.key);
        self.path.set_text(&dest.to_string_lossy());
        self.path.set_tooltip_text(Some(&dest.to_string_lossy()));
    }

    fn store_preferences(&self) -> Result<(), String> {
        let mut new = self.settings.borrow().clone();
        new.worktree_root = self.root.text().to_string();
        new.fetch_before_create = self.fetch.is_active();
        new.editor = selected_text(&self.editor)
            .unwrap_or_else(|| "code".to_owned());
        let buffer = self.codex_instructions.buffer();
        new.codex_instructions = buffer.text(
            &buffer.start_iter(), &buffer.end_iter(), false,
        ).to_string();
        new.codex_yolo = self.codex_yolo.is_active();
        if let Some(index) = selected_index(&self.repository)
            && let Some(repo) = new.repositories.get_mut(index)
        {
            // Skipping setup for one worktree must not erase a saved
            // per-repository command used by later tickets.
            if self.run_setup.is_active() {
                repo.setup = self.setup.text().to_string();
            }
        }
        preferences::save_git(&new).map_err(|e| e.to_string())?;
        *self.settings.borrow_mut() = new;
        Ok(())
    }

    fn create_worktree(self: &Rc<Self>) {
        let Some(repo) = self.selected() else { return; };
        let Some(base) = selected_text(&self.base) else {
            report(&self.info, "Select a base branch"); return;
        };
        let branch = self.branch.text().trim().to_owned();
        if branch.is_empty() { report(&self.info, "Enter a branch name"); return; }
        if !git::branch_matches_issue(&branch, &self.key) {
            report(&self.info, "Branch name must start with the ticket key (optionally after a prefix such as feature/).");
            return;
        }
        if let Err(error) = self.store_preferences() {
            report(&self.info, &error); return;
        }
        let repo_path = repo.path.clone();
        let repo_name = repo.name.clone();
        let origin_branch = branch.clone();
        let origin_base = base.clone();
        let target = expand_home(&self.root.text()).join(&repo.name).join(&self.key);
        let script = if self.run_setup.is_active() { self.setup.text().to_string() }
            else { String::new() };
        let fetch = self.fetch.is_active();
        self.create.set_sensitive(false);
        report(&self.info, "Creating worktree and running setup…");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let created = git::create(&CreateWorktree {
                repository: Path::new(&repo.path), destination: &target,
                branch: &branch, base: &base, fetch
            });
            let result = match created {
                Ok(created_branch) => {
                    let setup_result = git::run_setup(&target, &script).map_err(|e| e.to_string());
                    (Some(target), setup_result, created_branch)
                }
                Err(error) => (None, Err(error.to_string()), false),
            };
            let _ = tx.send(result);
        });
        let view = self.clone();
        poll(rx, move |(path, result, created_branch)| {
            if let Some(path) = path {
                {
                    let mut settings = view.settings.borrow_mut();
                    settings.record_usage(&view.site, &view.key, &repo_path);
                    if created_branch && origin_base != "HEAD" {
                        settings.remember_worktree_origin(
                            &repo_path, &path.to_string_lossy(), &origin_branch, &origin_base,
                        );
                    }
                }
                if let Err(error) = preferences::save_git(&view.settings.borrow()) {
                    report(&view.info, &format!("Worktree created; failed to save preference: {error}"));
                }
                if let Err(error) = preferences::record_activity(
                    &view.site, &view.key, &format!("Created worktree · {repo_name}"),
                ) {
                    eprintln!("Could not save activity history: {error}");
                }
                view.refresh();
                match result {
                    Ok(log) => {
                        view.show_log(&log);
                        report(&view.info, "Worktree created.");
                    }
                    Err(error) => {
                        view.show_log(&error);
                        report(&view.info, "Setup failed. You can retry or open the worktree.");
                    },
                }
            } else if let Err(error) = result {
                report(&view.info, &error);
                view.create.set_sensitive(true);
            }
        });
    }

    fn confirm_manual_removal(self: &Rc<Self>) {
        let Some(tree) = self.active_tree.borrow().clone() else { return; };
        let Some(repo) = self.selected() else { return; };
        let chosen_target = selected_text(&self.cleanup_target)
            .unwrap_or_else(|| "the selected target".to_owned());
        let branch = tree.branch.as_deref().unwrap_or("Detached HEAD");
        let confirmation = gtk::AlertDialog::builder()
            .message("Remove without Git merge proof?")
            .detail(format!(
                "Only continue if you independently verified that the PR for {branch} was completed into {chosen_target} and that NO commits were added to the branch afterward.\n\nThe linked worktree and local branch will be deleted despite the missing Git ancestry proof. Primary checkouts and uncommitted changes remain protected. Remote branches are never deleted."
            ))
            .buttons(["Cancel", "Remove locally anyway"])
            .cancel_button(0)
            .default_button(0)
            .modal(true)
            .build();
        let view = self.clone();
        confirmation.choose(Some(&self.dialog), None::<&gtk::gio::Cancellable>, move |response| {
            if !matches!(response, Ok(1)) { return; }
            view.manual_remove.set_sensitive(false);
            view.remove.set_sensitive(false);
            report(&view.info, "Removing locally after your explicit confirmation…");
            let (tx, rx) = mpsc::channel();
            let repo_path = repo.path.clone();
            let repo_name = repo.name.clone();
            let tree_for_git = tree.clone();
            let worktree_path = tree.path.clone();
            thread::spawn(move || {
                let result = git::remove_manually_confirmed_worktree(
                    Path::new(&repo_path), &tree_for_git
                ).map_err(|error| error.to_string());
                let _ = tx.send(result);
            });
            let view = view.clone();
            poll(rx, move |result| {
                view.manual_remove.set_sensitive(true);
                view.remove.set_sensitive(true);
                match result {
                    Ok(()) => {
                        view.settings.borrow_mut().forget_worktree_origin(
                            &worktree_path.to_string_lossy(),
                        );
                        if let Err(error) = preferences::save_git(&view.settings.borrow()) {
                            report(&view.info, &format!(
                                "Worktree removed, but preference cleanup failed: {error}"
                            ));
                        } else {
                            report(&view.info, "Worktree and local branch removed.");
                        }
                        if let Err(error) = preferences::record_activity(
                            &view.site, &view.key, &format!("Removed worktree · {repo_name}"),
                        ) {
                            eprintln!("Could not save activity history: {error}");
                        }
                        view.refresh();
                    }
                    Err(error) => report(&view.info, &error),
                }
            });
        });
    }


    fn refresh_archives(&self) {
        let Some(repo) = self.selected() else {
            self.archive_box.set_visible(false);
            return;
        };
        match git::archived_work(Path::new(&repo.path), &self.key) {
            Ok(archives) => {
                set_choices(&self.archive_picker, &archives, 0);
                self.archive_box.set_visible(!archives.is_empty());
                self.archive_restore.set_sensitive(self.active_tree.borrow().is_some());
            }
            Err(error) => {
                self.archive_box.set_visible(false);
                report(&self.info, &format!("Cannot list archives: {error:#}"));
            }
        }
    }

    fn confirm_restart(self: &Rc<Self>) {
        let Some(tree) = self.active_tree.borrow().clone() else { return; };
        let Some(repo) = self.selected() else { return; };
        let Some(branch) = tree.branch.as_deref() else { return; };
        let path = Path::new(&repo.path);
        let bases: Vec<String> = match git::available_bases(path) {
            Ok(bases) => bases.into_iter()
                .filter(|base| base != "HEAD" && base != branch).collect(),
            Err(error) => {
                report(&self.info, &format!("Cannot list base branches: {error:#}"));
                return;
            }
        };
        if bases.is_empty() {
            report(&self.info, "No base branches are available for this repository.");
            return;
        }
        let origin = self.settings.borrow().worktree_origin(
            &repo.path, &tree.path.to_string_lossy(), branch,
        ).map(str::to_owned);
        let suggested = origin.unwrap_or_else(|| git::recommended_base(path));
        let selected = bases.iter().position(|base| base == &suggested);

        let window = gtk::Window::builder().title("Archive and restart worktree")
            .transient_for(&self.dialog).modal(true).default_width(480).build();
        crate::dialog::close_on_escape(&window);
        let layout = gtk::Box::new(gtk::Orientation::Vertical, 12);
        layout.set_margin_start(18);
        layout.set_margin_end(18);
        layout.set_margin_top(18);
        layout.set_margin_bottom(18);
        let picker = gtk::DropDown::from_strings(&[]);
        picker.set_enable_search(true);
        set_choices(&picker, &bases, selected.unwrap_or(0));
        if selected.is_none() {
            picker.set_selected(u32::MAX);
        }
        layout.append(&field("Restart from base branch", &picker));
        layout.append(&label(
            "Save all commits, staged changes and untracked files to a local archive, then restart from the selected branch. Ignored files stay in place. If the ticket branch is published, a new ticket branch is created and the original branch and its PR remain unchanged. Close running Codex sessions and stop editing before continuing."
        ));
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let restart = gtk::Button::with_label("Archive and restart");
        restart.add_css_class("destructive-action");
        restart.set_sensitive(selected.is_some());
        buttons.append(&cancel);
        buttons.append(&restart);
        layout.append(&buttons);
        window.set_child(Some(&layout));
        {
            let restart = restart.downgrade();
            picker.connect_selected_notify(move |picker| {
                if let Some(restart) = restart.upgrade() {
                    restart.set_sensitive(selected_text(picker).is_some());
                }
            });
        }
        {
            let window = window.downgrade();
            cancel.connect_clicked(move |_| {
                if let Some(window) = window.upgrade() { window.close(); }
            });
        }
        {
            let window = window.downgrade();
            let view = self.clone();
            restart.connect_clicked(move |_| {
                let Some(base) = selected_text(&picker) else { return; };
                if let Some(window) = window.upgrade() { window.close(); }
                view.switch_archived_work(repo.clone(), tree.clone(), base, false);
            });
        }
        window.present();
    }

    fn confirm_restore(self: &Rc<Self>) {
        let Some(tree) = self.active_tree.borrow().clone() else { return; };
        let Some(repo) = self.selected() else { return; };
        let Some(archive) = selected_text(&self.archive_picker) else { return; };
        let confirmation = gtk::AlertDialog::builder()
            .message("Restore archived work?")
            .detail(format!(
                "Archive the current work first, then restore {archive} into this worktree. Published branches are kept unchanged and a new ticket branch is created if needed. The selected archive remains available. Restored changes are committed snapshots.\n\nClose running Codex sessions and stop editing before continuing."
            ))
            .buttons(["Cancel", "Archive current and restore"])
            .cancel_button(0).default_button(0).modal(true).build();
        let view = self.clone();
        confirmation.choose(Some(&self.dialog), None::<&gtk::gio::Cancellable>, move |response| {
            if !matches!(response, Ok(1)) { return; }
            view.switch_archived_work(repo.clone(), tree.clone(), archive.clone(), true);
        });
    }

    fn switch_archived_work(self: &Rc<Self>, repo: GitRepository, tree: Worktree,
        target: String, restore: bool)
    {
        self.dialog.set_sensitive(false);
        report(&self.info, "Saving local snapshot…");
        let (tx, rx) = mpsc::channel();
        let key = self.key.clone();
        let repo_path = repo.path.clone();
        let worker_target = target.clone();
        let worker_tree = tree.clone();
        thread::spawn(move || {
            let path = Path::new(&repo_path);
            let result = if restore {
                git::restore_archive(path, &worker_tree, &key, &worker_target)
            } else {
                git::restart_worktree(path, &worker_tree, &key, &worker_target)
            };
            let _ = tx.send(result.map_err(|error| format!("{error:#}")));
        });
        let view = self.clone();
        poll(rx, move |result| {
            view.dialog.set_sensitive(true);
            view.refresh();
            match result {
                Ok(archive) => {
                    let action = if restore { "Restored archived work" } else { "Restarted worktree" };
                    let mut message = format!("{action}. Previous work saved as {archive}.");
                    let current_branch = view.trees.borrow().iter()
                        .find(|candidate| candidate.path == tree.path)
                        .and_then(|candidate| candidate.branch.clone());
                    if let Some(branch) = current_branch.as_deref()
                        && tree.branch.as_deref() != Some(branch)
                    {
                        message.push_str(&format!(" New branch: {branch}. Original branch unchanged."));
                    }
                    if !restore && let Some(branch) = current_branch.as_deref() {
                        view.settings.borrow_mut().forget_worktree_origin(
                            &tree.path.to_string_lossy(),
                        );
                        view.settings.borrow_mut().remember_worktree_origin(
                            &repo.path, &tree.path.to_string_lossy(), branch, &target,
                        );
                        if let Err(error) = preferences::save_git(&view.settings.borrow()) {
                            message.push_str(&format!(" Could not save starting point: {error}"));
                        }
                    }
                    if let Err(error) = preferences::record_activity(
                        &view.site, &view.key, &format!("{action} · {}", repo.name),
                    ) {
                        eprintln!("Could not save activity history: {error}");
                    }
                    report(&view.info, &message);
                }
                Err(error) => report(&view.info, &error),
            }
        });
    }

    fn show_archive_diff(self: &Rc<Self>) {
        let Some(repo) = self.selected() else { return; };
        let Some(archive) = selected_text(&self.archive_picker) else { return; };
        let key = self.key.clone();
        let (tx, rx) = mpsc::channel();
        let archive_worker = archive.clone();
        thread::spawn(move || {
            let path = Path::new(&repo.path);
            let base = git::recommended_base(path);
            let result = git::archive_diff(path, &key, &archive_worker, &base)
                .map(|diff| (base, diff)).map_err(|error| format!("{error:#}"));
            let _ = tx.send(result);
        });
        let view = self.clone();
        poll(rx, move |result| match result {
            Ok((base, diff)) => {
                let window = gtk::Window::builder()
                    .title(format!("Archived diff · {archive}"))
                    .transient_for(&view.dialog).modal(true)
                    .default_width(900).default_height(650).build();
                crate::dialog::close_on_escape(&window);
                let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
                content.append(&label(&format!("Changes since common ancestor with {base}")));
                let text = gtk::TextView::new();
                text.set_editable(false);
                text.set_monospace(true);
                text.buffer().set_text(if diff.is_empty() { "No changes." } else { &diff });
                let scroll = gtk::ScrolledWindow::new();
                scroll.set_vexpand(true);
                scroll.set_hexpand(true);
                scroll.set_child(Some(&text));
                content.append(&scroll);
                window.set_child(Some(&content));
                window.present();
            }
            Err(error) => report(&view.info, &error),
        });
    }

    fn open_archived_work(self: &Rc<Self>) {
        let Some(repo) = self.selected() else { return; };
        let Some(archive) = selected_text(&self.archive_picker) else { return; };
        let Some(id) = archive.rsplit('/').next() else { return; };
        let destination = expand_home(&self.root.text()).join(&repo.name)
            .join(".archives").join(&self.key).join(id);
        let editor = selected_text(&self.editor).unwrap_or_else(|| "code".into());
        let key = self.key.clone();
        self.dialog.set_sensitive(false);
        report(&self.info, "Opening archived snapshot in a separate worktree…");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = git::open_archive(Path::new(&repo.path), &key, &archive,
                &destination, &editor).map_err(|error| format!("{error:#}"));
            let _ = tx.send(result);
        });
        let view = self.clone();
        poll(rx, move |result| {
            view.dialog.set_sensitive(true);
            match result {
                Ok(()) => report(&view.info, "Archive opened in a separate worktree."),
                Err(error) => report(&view.info, &error),
            }
        });
    }

    fn setup_again(self: &Rc<Self>) {
        let Some(tree) = self.active_tree.borrow().clone() else { return; };
        let script = self.setup.text().to_string();
        if script.trim().is_empty() { report(&self.info, "No setup command configured"); return; }
        if let Err(error) = self.store_preferences() { report(&self.info, &error); return; }
        self.retry.set_sensitive(false);
        report(&self.info, "Running repository setup…");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || { let _ = tx.send(git::run_setup(&tree.path, &script)); });
        let view = self.clone();
        poll(rx, move |result| {
            view.retry.set_sensitive(true);
            match result {
                Ok(log) => {
                    view.show_log(&log);
                    report(&view.info, "Setup completed successfully.");
                }
                Err(error) => {
                    view.show_log(&error.to_string());
                    report(&view.info, "Setup failed. See log.");
                }
            }
        });
    }

    fn confirm_remove(self: &Rc<Self>) {
        let Some(tree) = self.active_tree.borrow().clone() else { return; };
        let Some(repo) = self.selected() else { return; };
        let Some(base) = selected_text(&self.cleanup_target) else {
            self.cleanup_choices.set_visible(true);
            self.cleanup_change.set_label("Hide");
            report(&self.info, "Choose the branch to verify the merge against.");
            return;
        };
        self.manual_remove.set_visible(false);
        let confirmation = gtk::AlertDialog::builder()
            .message("Remove worktree and branch?")
            .detail(format!(
                "Remove {} and its local branch only if clean and provably merged into {}?\n\nIgnored files (including node_modules) may be deleted. Remote branches are never deleted.",
                tree.path.display(), base,
            ))
            .buttons(["Cancel", "Remove"])
            .cancel_button(0)
            .default_button(0)
            .modal(true)
            .build();
        let view = self.clone();
        confirmation.choose(Some(&self.dialog), None::<&gtk::gio::Cancellable>, move |response| {
            if !matches!(response, Ok(1)) { return; }
            view.remove.set_sensitive(false);
            report(&view.info, "Verifying merge and removing worktree…");
            let repo = repo.clone();
            let repo_name = repo.name.clone();
            let worktree_path = tree.path.clone();
            let tree_for_git = tree.clone();
            let base = base.clone();
            let key = view.key.clone();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let result = git::remove_merged(Path::new(&repo.path), &tree_for_git, &base, &key)
                    .map_err(|e| e.to_string());
                let _ = tx.send(result);
            });
            let view = view.clone();
            poll(rx, move |result| {
                view.remove.set_sensitive(true);
                match result {
                    Ok(()) => {
                        view.settings.borrow_mut().forget_worktree_origin(
                            &worktree_path.to_string_lossy(),
                        );
                        if let Err(error) = preferences::save_git(&view.settings.borrow()) {
                            report(&view.info, &format!(
                                "Worktree removed, but preference cleanup failed: {error}"
                            ));
                        } else {
                            report(&view.info, "Worktree and local branch removed.");
                        }
                        if let Err(error) = preferences::record_activity(
                            &view.site, &view.key, &format!("Removed worktree · {repo_name}"),
                        ) {
                            eprintln!("Could not save activity history: {error}");
                        }
                        view.refresh();
                    }
                    Err(error) => {
                        report(&view.info, &error);
                        if error.starts_with(git::MERGE_NOT_CONFIRMED) {
                            view.cleanup_choices.set_visible(true);
                            view.cleanup_change.set_label("Hide");
                            view.manual_remove.set_visible(true);
                        }
                    },
                }
            });
        });
    }
}

fn open_selected(view: &Rc<View>) {
    let Some(tree) = view.active_tree.borrow().clone() else { return; };
    let editor = selected_text(&view.editor)
        .unwrap_or_else(|| "code".into());
    if let Err(error) = view.store_preferences() {
        report(&view.info, &error); return;
    }
    match git::open_editor(&tree.path, &editor) {
        Ok(()) => view.dialog.close(),
        Err(error) => report(&view.info, &error.to_string()),
    }
}

fn scan_dialog(view: &Rc<View>, root: PathBuf, results: Vec<PathBuf>) {
    if results.is_empty() {
        report(&view.info, "No Git repositories found in the selected folder.");
        return;
    }
    let window = gtk::Window::builder().title("Found repositories")
        .default_width(520).default_height(420).modal(true)
        .transient_for(&view.dialog).build();
    crate::dialog::close_on_escape(&window);
    let layout = gtk::Box::new(gtk::Orientation::Vertical, 12);
    layout.set_margin_start(18);
    layout.set_margin_end(18);
    layout.set_margin_top(18);
    layout.set_margin_bottom(18);
    layout.append(&label("Select repositories to register"));
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    let choices = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let mut checks = Vec::new();
    for repo in results {
        let check = gtk::CheckButton::with_label(&repo.to_string_lossy());
        check.set_active(true);
        choices.append(&check);
        checks.push((check, repo));
    }
    scroll.set_child(Some(&choices));
    layout.append(&scroll);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let add = gtk::Button::with_label("Add selected");
    add.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&add);
    layout.append(&buttons);
    window.set_child(Some(&layout));
    {
        let window = window.clone();
        cancel.connect_clicked(move |_| window.close());
    }
    {
        let window = window.clone();
        let view = view.clone();
        add.connect_clicked(move |_| {
            let mut errors = Vec::new();
            for (check, repo) in &checks {
                if check.is_active()
                    && let Err(error) = register_repository(&view.settings, repo.clone())
                {
                    errors.push(error);
                }
            }
            let mut settings = view.settings.borrow().clone();
            let root = root.to_string_lossy().to_string();
            if !settings.scan_roots.contains(&root) { settings.scan_roots.push(root); }
            if let Err(error) = preferences::save_git(&settings) {
                errors.push(error.to_string());
            } else {
                *view.settings.borrow_mut() = settings;
            }
            let preference = view.settings.borrow().preferred_index(&view.site, &view.key);
            view.reload_repositories(preference);
            report(&view.info, if errors.is_empty() {
                "Repositories registered."
            } else {
                "Some repositories could not be registered (check duplicate names)."
            });
            window.close();
        });
    }
    window.present();
}

pub fn show(
    parent: &adw::ApplicationWindow,
    site: &str,
    key: &str,
    summary: &str,
    issue: Option<Issue>,
    account: Option<Credentials>,
) -> gtk::Window {
    let settings = match preferences::load_git() {
        Ok(s) => s,
        Err(error) => {
            let dialog = gtk::Window::builder().title("Git configuration error")
                .transient_for(parent).modal(true).default_width(420).build();
            crate::dialog::close_on_escape(&dialog);
            dialog.set_child(Some(&label(&error.to_string())));
            dialog.present();
            return dialog;
        }
    };
    let dialog = gtk::Window::builder().title(format!("Development · {key}"))
        .transient_for(parent).modal(true).default_width(620)
        // Tall enough to show the normal create/existing-worktree form without scrolling.
        // Smaller displays can still scroll the content with the footer always visible.
        .default_height(650).build();
    crate::dialog::close_on_escape(&dialog);
    dialog.add_css_class("git-worktree-dialog");

    // The title and all routine controls stay compact. Rarely used repository
    // registration and setup configuration belong in disclosure menus.
    let surface = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    let main = gtk::Box::new(gtk::Orientation::Vertical, 14);
    main.add_css_class("git-dialog-content");
    scroll.set_child(Some(&main));
    surface.append(&scroll);

    let hero = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let eyebrow = label(&format!("{key} · DEVELOPMENT"));
    eyebrow.add_css_class("git-dialog-eyebrow");
    hero.append(&eyebrow);
    let heading = label(summary);
    heading.add_css_class("git-dialog-title");
    heading.set_wrap(true);
    heading.set_lines(2);
    heading.set_ellipsize(gtk::pango::EllipsizeMode::End);
    hero.append(&heading);
    main.append(&hero);

    let section = gtk::Box::new(gtk::Orientation::Vertical, 12);
    section.add_css_class("git-dialog-section");
    main.append(&section);
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 7);
    let repository = gtk::DropDown::from_strings(&[]);
    repository.set_hexpand(true);
    repository.add_css_class("git-repository-choice");
    let manage = gtk::MenuButton::new();
    manage.set_icon_name("emblem-system-symbolic");
    manage.add_css_class("flat");
    manage.add_css_class("git-small-action");
    manage.set_tooltip_text(Some("Add or scan repositories"));
    let add = gtk::Button::with_label("Add folder…");
    let scan = gtk::Button::with_label("Scan folder…");
    let repo_menu = gtk::Popover::new();
    let repo_actions = gtk::Box::new(gtk::Orientation::Vertical, 4);
    repo_actions.add_css_class("git-menu-actions");
    for button in [&add, &scan] {
        button.set_halign(gtk::Align::Fill);
        button.add_css_class("flat");
        repo_actions.append(button);
    }
    repo_menu.set_child(Some(&repo_actions));
    manage.set_popover(Some(&repo_menu));
    controls.append(&repository);
    controls.append(&manage);
    section.append(&field("Repository", &controls));

    let summary_label = label("");
    summary_label.add_css_class("git-dialog-status");
    summary_label.set_visible(false);
    section.append(&summary_label);

    let new_box = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let base = gtk::DropDown::from_strings(&[]);
    base.set_hexpand(true);
    new_box.append(&field("Starting point", &base));

    let branch = gtk::Entry::new();
    branch.set_hexpand(true);
    branch.set_text(&issue_detail::suggested_branch_name(key, summary));
    branch.set_tooltip_text(Some(&issue_detail::suggested_branch_name(key, summary)));
    let branch_actions = gtk::Box::new(gtk::Orientation::Horizontal, 7);
    branch_actions.append(&branch);
    let copy_branch = gtk::Button::from_icon_name("edit-copy-symbolic");
    copy_branch.add_css_class("flat");
    copy_branch.add_css_class("git-small-action");
    copy_branch.set_tooltip_text(Some("Copy branch name"));
    branch_actions.append(&copy_branch);
    new_box.append(&field("New branch", &branch_actions));
    {
        let branch = branch.clone();
        copy_branch.connect_clicked(move |_| {
            if let Some(display) = gtk::gdk::Display::default() {
                display.clipboard().set_text(&branch.text());
            }
        });
    }
    section.append(&new_box);

    // Existing worktrees have their own focused state, never the create form.
    let existing_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    existing_box.set_visible(false);
    let existing_caption = label("EXISTING WORKTREE");
    existing_caption.add_css_class("git-dialog-eyebrow");
    existing_box.append(&existing_caption);
    let tree_picker = gtk::DropDown::from_strings(&[]);
    tree_picker.set_hexpand(true);
    tree_picker.set_visible(false);
    existing_box.append(&tree_picker);
    let existing_branch = label("");
    existing_branch.set_selectable(true);
    existing_branch.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    existing_branch.add_css_class("git-branch-name");
    existing_box.append(&existing_branch);
    let cleanup_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let cleanup_summary = label("Verify merged into: Checking…");
    cleanup_summary.set_wrap(false);
    cleanup_summary.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    cleanup_summary.set_hexpand(true);
    cleanup_row.append(&cleanup_summary);
    let cleanup_change = gtk::Button::with_label("Change");
    cleanup_change.add_css_class("flat");
    cleanup_change.add_css_class("git-small-action");
    cleanup_row.append(&cleanup_change);
    existing_box.append(&cleanup_row);
    let cleanup_target = gtk::DropDown::from_strings(&[]);
    cleanup_target.set_hexpand(true);
    let cleanup_choices = field("Check merge into", &cleanup_target);
    cleanup_choices.set_visible(false);
    existing_box.append(&cleanup_choices);
    let manual_remove = gtk::Button::with_label("PR completed? Remove locally…");
    manual_remove.add_css_class("flat");
    manual_remove.add_css_class("git-small-action");
    manual_remove.set_halign(gtk::Align::Start);
    manual_remove.set_visible(false);
    manual_remove.set_tooltip_text(Some(
        "Only after independently verifying that the PR included every commit on this branch",
    ));
    existing_box.append(&manual_remove);
    section.append(&existing_box);

    let destination = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    destination.add_css_class("git-dialog-destination");
    let location_icon = gtk::Image::from_icon_name("folder-symbolic");
    location_icon.add_css_class("git-destination-icon");
    destination.append(&location_icon);
    let path = label("");
    path.set_wrap(false);
    path.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    path.set_hexpand(true);
    path.set_selectable(true);
    path.add_css_class("git-dialog-path");
    destination.append(&path);
    let copy_path = gtk::Button::from_icon_name("edit-copy-symbolic");
    copy_path.add_css_class("flat");
    copy_path.add_css_class("git-small-action");
    copy_path.set_tooltip_text(Some("Copy worktree directory"));
    destination.append(&copy_path);
    {
        let path = path.clone();
        copy_path.connect_clicked(move |_| {
            if let Some(display) = gtk::gdk::Display::default() {
                display.clipboard().set_text(&path.text());
            }
        });
    }
    section.append(&destination);

    let fetch = gtk::CheckButton::with_label("Fetch remote refs before creating");
    fetch.set_active(settings.fetch_before_create);
    new_box.append(&fetch);

    let run_setup = gtk::CheckButton::with_label("Run repository setup once after creating");
    new_box.append(&run_setup);


    let archive_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    archive_box.add_css_class("git-dialog-section");
    archive_box.set_visible(false);
    let archive_heading = label("ARCHIVED WORK");
    archive_heading.add_css_class("git-dialog-eyebrow");
    archive_box.append(&archive_heading);
    let archive_picker = gtk::DropDown::from_strings(&[]);
    archive_picker.set_hexpand(true);
    archive_box.append(&archive_picker);
    let archive_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let archive_diff = gtk::Button::with_label("View diff");
    let archive_open = gtk::Button::with_label("Open in editor");
    let archive_restore = gtk::Button::with_label("Restore…");
    for action in [&archive_diff, &archive_open, &archive_restore] {
        archive_actions.append(action);
    }
    archive_box.append(&archive_actions);
    main.append(&archive_box);

    let options = gtk::Expander::new(Some("Advanced options"));
    options.add_css_class("git-dialog-options");
    let advanced = gtk::Box::new(gtk::Orientation::Vertical, 12);
    advanced.add_css_class("git-dialog-advanced");
    let setup = gtk::Entry::new();
    setup.set_placeholder_text(Some("e.g. npm install"));
    advanced.append(&field("Setup command", &setup));
    let root = gtk::Entry::new();
    root.set_text(&settings.worktree_root);
    let root_field = field("Worktree root (~/Worktrees/<repo>/<ticket>)", &root);
    advanced.append(&root_field);
    let editor = gtk::DropDown::from_strings(&["code", "codium"]);
    editor.set_selected(if settings.editor == "codium" { 1 } else { 0 });
    advanced.append(&field("Editor", &editor));
    let codex_yolo = gtk::CheckButton::with_label("Run Codex in YOLO mode");
    codex_yolo.set_active(settings.codex_yolo);
    codex_yolo.set_tooltip_text(Some(
        "No approval prompts and no sandbox (--yolo). Applies to every Codex launch.",
    ));
    advanced.append(&codex_yolo);
    let codex_instructions = gtk::TextView::new();
    codex_instructions.set_wrap_mode(gtk::WrapMode::WordChar);
    codex_instructions.buffer().set_text(&settings.codex_instructions);
    let instructions_scroll = gtk::ScrolledWindow::new();
    instructions_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    instructions_scroll.set_min_content_height(110);
    instructions_scroll.add_css_class("frame");
    instructions_scroll.set_child(Some(&codex_instructions));
    advanced.append(&field("Codex instructions", &instructions_scroll));
    let codex_hint = label(
        "Optional instructions for every Codex run, including checks. You can refer to installed skills, e.g. $superpowers:using-superpowers. Skills must be installed in Codex CLI.",
    );
    codex_hint.add_css_class("dim-label");
    advanced.append(&codex_hint);
    options.set_child(Some(&advanced));
    main.append(&options);

    let info = label("");
    info.set_selectable(true);
    info.set_visible(false);
    info.add_css_class("git-dialog-message");
    main.append(&info);
    let log_scroller = gtk::ScrolledWindow::new();
    log_scroller.set_min_content_height(100);
    log_scroller.set_max_content_height(155);
    log_scroller.set_visible(false);
    log_scroller.add_css_class("git-dialog-log");
    let log = gtk::TextView::new();
    log.set_monospace(true);
    log.set_editable(false);
    log.set_cursor_visible(false);
    log.set_wrap_mode(gtk::WrapMode::WordChar);
    log_scroller.set_child(Some(&log));
    main.append(&log_scroller);

    // Footer stays visible when the log or advanced settings grow vertically.
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 9);
    footer.add_css_class("git-dialog-footer");
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("flat");
    footer.append(&cancel);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    footer.append(&spacer);
    let more = gtk::MenuButton::new();
    more.set_icon_name("view-more-symbolic");
    more.set_tooltip_text(Some("More worktree actions"));
    more.set_visible(false);
    let actions = gtk::Box::new(gtk::Orientation::Vertical, 4);
    actions.add_css_class("git-menu-actions");
    let retry = gtk::Button::with_label("Run setup again");
    let remove = gtk::Button::with_label("Remove worktree…");
    let restart = gtk::Button::with_label("Restart worktree…");
    for action in [&retry, &restart, &remove] {
        action.add_css_class("flat");
        action.set_halign(gtk::Align::Fill);
        actions.append(action);
    }
    let actions_popover = gtk::Popover::new();
    actions_popover.set_child(Some(&actions));
    more.set_popover(Some(&actions_popover));
    footer.append(&more);
    let open = gtk::Button::with_label("Open in VS Code");
    let terminal = gtk::Button::with_label("Open in Terminal");
    let codex_mode = issue.as_ref().map(codex::CodexMode::for_issue)
        .unwrap_or(codex::CodexMode::Fix);
    let codex = gtk::Button::with_label(codex_mode.label());
    codex.add_css_class("suggested-action");
    codex.set_tooltip_text(Some(codex_mode.tooltip()));
    let create = gtk::Button::with_label("Create worktree");
    create.add_css_class("suggested-action");
    footer.append(&open);
    footer.append(&terminal);
    footer.append(&codex);
    footer.append(&create);
    surface.append(&footer);
    dialog.set_child(Some(&surface));
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| dialog.close());
    }
    {
        let open = open.clone();
        editor.connect_selected_notify(move |dropdown| {
            open.set_label(if selected_text(dropdown).as_deref() == Some("codium") {
                "Open in VSCodium"
            } else {
                "Open in VS Code"
            });
        });
    }
    let preferred = settings.repositories.iter().position(|repo| {
        git::matching_worktrees(Path::new(&repo.path), key)
            .is_ok_and(|trees| !trees.is_empty())
    }).or_else(|| settings.preferred_index(site, key));
    let view = Rc::new(View {
        dialog: dialog.clone(), settings: Rc::new(RefCell::new(settings)),
        site: site.into(), key: key.into(), codex_mode,
        suggested_branch: issue_detail::suggested_branch_name(key, summary),
        repository: repository.clone(),
        base, cleanup_target, cleanup_summary, cleanup_choices, cleanup_change, manual_remove,
        branch, root, root_field, editor, codex_instructions, codex_yolo,
        setup, run_setup, fetch,
        summary: summary_label, path, existing_branch, existing_box, new_box,
        tree_picker, trees: Rc::new(RefCell::new(Vec::new())), more,
        info, log, log_scroller, create, open, codex, retry, terminal, remove,
        archive_box, archive_picker, archive_restore,
        active_tree: Rc::new(RefCell::new(None)),
    });
    {
        let view = view.clone();
        view.codex_instructions.buffer().connect_changed(move |_| {
            if let Err(error) = view.store_preferences() {
                report(&view.info, &format!("Cannot save Codex instructions: {error}"));
            }
        });
    }
    {
        let view = view.clone();
        view.codex_yolo.clone().connect_toggled(move |_| {
            if let Err(error) = view.store_preferences() {
                report(&view.info, &format!("Cannot save Codex launch mode: {error}"));
            }
        });
    }
    {
        let view = view.clone();
        repository.connect_selected_notify(move |_| view.refresh());
    }
    {
        let view = view.clone();
        view.tree_picker.clone().connect_selected_notify(move |_| view.choose_tree());
    }
    {
        let view = view.clone();
        view.manual_remove.clone().connect_clicked(move |_| {
            view.confirm_manual_removal();
        });
    }
    {
        let view = view.clone();
        view.cleanup_change.clone().connect_clicked(move |_| {
            let visible = !view.cleanup_choices.is_visible();
            view.cleanup_choices.set_visible(visible);
            view.cleanup_change.set_label(if visible { "Hide" } else { "Change" });
        });
    }
    {
        let view = view.clone();
        view.cleanup_target.clone().connect_selected_notify(move |dropdown| {
            if let Some(base) = selected_text(dropdown) {
                view.cleanup_summary.set_text(&format!("Verify merged into: {base}"));
            }
        });
    }
    {
        let view = view.clone();
        view.root.connect_changed({
            let view = view.clone();
            move |_| view.update_path()
        });
    }
    {
        let view = view.clone();
        view.create.clone().connect_clicked(move |_| view.create_worktree());
    }
    {
        let view = view.clone();
        view.open.clone().connect_clicked(move |_| open_selected(&view));
    }
    {
        let view = view.clone();
        let issue = issue.clone();
        let account = account.clone();
        let site = site.to_owned();
        view.codex.clone().connect_clicked(move |_| {
            let Some(tree) = view.active_tree.borrow().clone() else { return };
            let Some(issue) = issue.as_ref() else {
                report(&view.info, "No Jira issue context available");
                return;
            };
            if codex_ui::open(&view.dialog, &tree.path, &site, issue, account.clone()) {
                // This is a modal worktree dialog; dismiss it to reveal the Codex tab.
                view.dialog.close();
            }
        });
    }
    {
        let view = view.clone();
        let menu = actions_popover.clone();
        view.retry.clone().connect_clicked(move |_| {
            menu.popdown();
            view.setup_again();
        });
    }
    {
        let view = view.clone();
        let menu = actions_popover.clone();
        view.remove.clone().connect_clicked(move |_| {
            menu.popdown();
            view.confirm_remove();
        });
    }
    {
        let view = view.clone();
        view.terminal.clone().connect_clicked(move |_| {
            if let Some(tree) = view.active_tree.borrow().clone()
                && let Err(error) = git::open_terminal(&tree.path)
            {
                report(&view.info, &error.to_string());
            }
        });
    }
    {
        let view = view.clone();
        let menu = repo_menu.clone();
        add.connect_clicked(move |_| {
            menu.popdown();
            let chooser = gtk::FileDialog::new();
            let view = view.clone();
            let parent = view.dialog.clone();
            chooser.select_folder(Some(&parent), None::<&gtk::gio::Cancellable>, move |result| {
                if let Ok(file) = result
                    && let Some(path) = file.path()
                {
                    match register_repository(&view.settings, path) {
                        Ok(()) => {
                            let selected = view.settings.borrow().repositories.len() - 1;
                            view.reload_repositories(Some(selected));
                            report(&view.info, "Repository registered.");
                        }
                        Err(error) => report(&view.info, &error),
                    }
                }
            });
        });
    }
    {
        let view = view.clone();
        let menu = repo_menu.clone();
        scan.connect_clicked(move |_| {
            menu.popdown();
            let chooser = gtk::FileDialog::new();
            let view = view.clone();
            let parent = view.dialog.clone();
            chooser.select_folder(Some(&parent), None::<&gtk::gio::Cancellable>, move |result| {
                if let Ok(file) = result
                    && let Some(root) = file.path()
                {
                    report(&view.info, "Scanning selected folder…");
                    let (tx, rx) = mpsc::channel();
                    let root_worker = root.clone();
                    thread::spawn(move || {
                        let _ = tx.send(git::discover(&root_worker, 3));
                    });
                    let view = view.clone();
                    poll(rx, move |results| {
                        report(&view.info, "");
                        scan_dialog(&view, root.clone(), results);
                    });
                }
            });
        });
    }

    {
        let view = view.clone();
        let menu = actions_popover.clone();
        restart.connect_clicked(move |_| {
            menu.popdown();
            view.confirm_restart();
        });
    }
    {
        let view = view.clone();
        archive_diff.connect_clicked(move |_| view.show_archive_diff());
    }
    {
        let view = view.clone();
        archive_open.connect_clicked(move |_| view.open_archived_work());
    }
    {
        let view = view.clone();
        view.archive_restore.clone().connect_clicked(move |_| view.confirm_restore());
    }
    view.reload_repositories(preferred);
    dialog.present();
    dialog
}
