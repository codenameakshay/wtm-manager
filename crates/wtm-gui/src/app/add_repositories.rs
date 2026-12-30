//! Adding repositories from folders: the folder picker, folders dropped on
//! the window, and folders the terminal command or macOS hands to the app.
//! All of them go through [`WtmApp::open_folders`].
//!
//! A folder that is a repository opens. In any other folder the app looks for
//! repositories and, when it finds several, lists them so they can be added
//! together.

use super::*;

use std::collections::VecDeque;

use gpui::ExternalPaths;

use crate::detail_panel::truncate_path_tail;

/// How many levels below the chosen folder are searched. Deep enough for
/// `~/code/<client>/<group>/<project>`.
const MAX_DEPTH: usize = 4;

/// How many folders one search may read, so choosing a whole home folder or a
/// network drive still ends.
const MAX_FOLDERS: usize = 20_000;

/// Large folders that never hold a project somebody works on.
const SKIPPED_FOLDERS: &[&str] = &["node_modules", "target", "Library"];

const DIALOG_WIDTH: f32 = 480.0;
const PATH_MAX_CHARS: usize = 58;

/// What the chosen folders turned out to be.
#[derive(Debug, PartialEq, Eq)]
enum Folders {
    /// Exactly one repository.
    One(PathBuf),
    /// Several, and every chosen folder is itself one of them.
    Repositories(Vec<PathBuf>),
    /// Several, found by searching. `cut_short` when [`MAX_FOLDERS`] ended
    /// the search early.
    Found {
        repos: Vec<PathBuf>,
        cut_short: bool,
    },
}

pub struct AddRepositoriesState {
    repos: Vec<FoundRepo>,
    cut_short: bool,
}

struct FoundRepo {
    path: PathBuf,
    selected: bool,
    already_added: bool,
}

impl AddRepositoriesState {
    fn selected(&self) -> Vec<PathBuf> {
        self.repos
            .iter()
            .filter(|repo| repo.selected && !repo.already_added)
            .map(|repo| repo.path.clone())
            .collect()
    }
}

const LOOKING_STATUS: &str = "looking for repositories…";

fn resolve_folders(folders: &[PathBuf]) -> Result<Folders, String> {
    resolve_folders_with_budget(folders, MAX_FOLDERS)
}

fn resolve_folders_with_budget(folders: &[PathBuf], mut budget: usize) -> Result<Folders, String> {
    let mut chosen = BTreeSet::new();
    let mut found = BTreeSet::new();
    let mut cut_short = false;
    for folder in folders {
        match std::fs::metadata(folder) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(format!("{} is not a folder", ui::display_path(folder))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("{} does not exist", ui::display_path(folder)));
            }
            Err(e) => {
                return Err(format!("could not open {}: {e}", ui::display_path(folder)));
            }
        }
        let enclosing = main_root(folder);
        if folder.join(".git").exists() {
            // A repository that cannot be resolved stays in the list, so
            // opening it reports why.
            chosen.insert(enclosing.unwrap_or_else(|| folder.clone()));
            continue;
        }
        // Search even inside a repository: a home folder kept in Git holds
        // `~/code`, and its projects are what the user means.
        let inside = find_repositories(folder, enclosing.is_some(), &mut budget, &mut cut_short)?;
        if inside.is_empty() {
            chosen.extend(enclosing);
        }
        found.extend(inside);
    }

    let all: Vec<PathBuf> = chosen.union(&found).cloned().collect();
    match all.as_slice() {
        [] => {
            let names = folders
                .iter()
                .map(|folder| ui::display_path(folder))
                .collect::<Vec<_>>()
                .join(", ");
            if cut_short {
                Err(format!(
                    "no Git repository found in {names} (search stopped early; choose a smaller folder)"
                ))
            } else {
                Err(format!("no Git repository found in {names}"))
            }
        }
        [only] => Ok(Folders::One(only.clone())),
        _ if found.is_empty() => Ok(Folders::Repositories(all)),
        _ => Ok(Folders::Found {
            repos: all,
            cut_short,
        }),
    }
}

fn main_root(folder: &Path) -> Option<PathBuf> {
    wtm::repo::discover(Some(folder))
        .ok()
        .map(|repo| repo.main_root)
}

/// Repositories below `root`, nearest folders first so a search that runs out
/// of `budget` has covered the top levels. Hidden folders, symlinks and the
/// inside of a repository are skipped. `skip_submodules` is for a `root` that
/// is itself inside a repository, whose submodules are not separate projects.
///
/// An unreadable `root` itself is reported as an error; unreadable
/// subdirectories below it are skipped so searching a broad folder still
/// succeeds.
fn find_repositories(
    root: &Path,
    skip_submodules: bool,
    budget: &mut usize,
    cut_short: &mut bool,
) -> Result<BTreeSet<PathBuf>, String> {
    let mut found = BTreeSet::new();
    if *budget == 0 {
        *cut_short = true;
        return Ok(found);
    }
    *budget -= 1;
    let mut queue = VecDeque::from([(root.to_path_buf(), 0usize)]);
    while let Some((folder, depth)) = queue.pop_front() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if depth == 0 => {
                return Err(format!("could not read {}: {e}", ui::display_path(&folder)));
            }
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || SKIPPED_FOLDERS.contains(&name.as_ref()) {
                continue;
            }
            if *budget == 0 {
                *cut_short = true;
                return Ok(found);
            }
            *budget -= 1;
            let path = entry.path();
            let git = path.join(".git");
            if git.exists() {
                if !(skip_submodules && git.is_file()) {
                    found.extend(main_root(&path));
                }
            } else if depth + 1 < MAX_DEPTH {
                queue.push_back((path, depth + 1));
            }
        }
    }
    Ok(found)
}

impl WtmApp {
    /// Open a native folder picker and add what the user chooses: the
    /// sidebar's Add Repository row, the first screen's button, `⌘⇧O`, the
    /// menus and the palette all come through here.
    pub(crate) fn on_add_repository(
        &mut self,
        _: &AddRepository,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() {
            return;
        }
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Add".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            // A cancelled picker and a failed one both mean "never mind".
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.open_folders(paths, window, cx))
                .ok();
        })
        .detach();
    }

    /// Open the repository in `folders`, or offer the repositories found
    /// inside them.
    pub(crate) fn open_folders(
        &mut self,
        folders: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if folders.is_empty() {
            return;
        }
        // The latest request wins, also over one that is still being read.
        self.open_generation += 1;
        let open_gen = self.open_generation;
        self.stop_looking();
        if let (Some(active), [folder]) = (&self.active, folders.as_slice()) {
            if active.path() == folder {
                return;
            }
        }
        self.set_info(LOOKING_STATUS, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let folders = resolve_folders(&folders)?;
                    let repo = match &folders {
                        Folders::One(path) => Some(
                            data::open_repo(path)
                                .map_err(|e| format!("could not open {}: {e}", path.display()))?,
                        ),
                        _ => None,
                    };
                    Ok::<_, String>((folders, repo))
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.open_generation != open_gen {
                    return;
                }
                this.stop_looking();
                match result {
                    Ok((_, Some(repo))) => this.show_repo(repo, window, cx),
                    Ok((Folders::Repositories(repos), None)) => this.add_repositories(repos, cx),
                    Ok((Folders::Found { repos, cut_short }, None)) => {
                        this.offer_repositories(repos, cut_short, window, cx)
                    }
                    Ok((Folders::One(_), None)) => {}
                    Err(e) => this.set_error(e, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Take down the "looking for repositories…" line of a search that ended
    /// or was overtaken.
    pub(super) fn stop_looking(&mut self) {
        if self
            .status
            .as_ref()
            .is_some_and(|s| s.text == LOOKING_STATUS)
        {
            self.status = None;
        }
    }

    /// Switch to `repo`. A request from outside can arrive while a dialog is
    /// open, and that dialog belongs to the repository being left.
    fn show_repo(&mut self, repo: OpenRepo, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .active
            .as_ref()
            .is_some_and(|r| r.path() == repo.path())
        {
            return;
        }
        self.close_dialog(window, cx);
        self.activate_repo(repo, cx);
    }

    fn offer_repositories(
        &mut self,
        repos: Vec<PathBuf>,
        cut_short: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let repos: Vec<FoundRepo> = repos
            .into_iter()
            .map(|path| FoundRepo {
                already_added: self.repos.iter().any(|entry| entry.path == path),
                selected: true,
                path,
            })
            .collect();
        if repos.iter().all(|repo| repo.already_added) {
            self.set_info(
                format!(
                    "all {} repositories are already in the sidebar",
                    repos.len()
                ),
                cx,
            );
            return;
        }
        self.close_dialog(window, cx);
        self.context_menu.close();
        self.context_menu_target = None;
        self.dialog = Some(Dialog::AddRepositories(AddRepositoriesState {
            repos,
            cut_short,
        }));
        self.focus_overlay(&self.dialog_safe_focus.clone(), window, cx);
        cx.notify();
    }

    fn update_found_repos(
        &mut self,
        update: impl FnOnce(&mut Vec<FoundRepo>),
        cx: &mut Context<Self>,
    ) {
        if let Some(Dialog::AddRepositories(state)) = &mut self.dialog {
            update(&mut state.repos);
            cx.notify();
        }
    }

    pub(super) fn confirm_add_repositories(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::AddRepositories(state)) = &self.dialog else {
            return;
        };
        let selected = state.selected();
        self.close_dialog(window, cx);
        self.add_repositories(selected, cx);
    }

    /// Put `paths` in the sidebar. With nothing open yet, or only one
    /// repository added, that one opens too.
    fn add_repositories(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let Some(first) = paths.first().cloned() else {
            return;
        };
        let count = paths.len();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let added: Vec<(RepoEntry, u64)> = paths
            .into_iter()
            .map(|path| {
                let name = path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into(),
                );
                let forgotten_gen = forgotten_gen_for(&path);
                let entry = RepoEntry {
                    path,
                    name,
                    last_opened: now,
                };
                (entry, forgotten_gen)
            })
            .collect();
        let mut newly_added = 0usize;
        for (entry, _) in &added {
            if !self.repos.iter().any(|known| known.path == entry.path) {
                self.repos.push(entry.clone());
                newly_added += 1;
            }
        }
        self.repos = sidebar_sorted(std::mem::take(&mut self.repos));

        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_spawn(async move {
                    let _guard = PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                    let mut reg = registry::load();
                    for (entry, forgotten_gen) in added {
                        if forgotten_gen_for(&entry.path) == forgotten_gen {
                            reg.remember(&entry.path, &entry.name);
                        }
                    }
                    registry::save(&reg)
                })
                .await;
            if let Err(e) = saved {
                this.update(cx, |this, cx| {
                    this.set_error(format!("could not save the repo list: {e}"), cx)
                })
                .ok();
            }
        })
        .detach();

        if count > 1 {
            if newly_added == 0 {
                self.set_info(
                    format!("all {count} repositories are already in the sidebar"),
                    cx,
                );
            } else if newly_added == 1 {
                self.set_info("added 1 repository", cx);
            } else {
                self.set_info(format!("added {newly_added} repositories"), cx);
            }
        }
        if count == 1 || (self.active.is_none() && self.host.is_none()) {
            self.select_repo(first, cx);
        }
        cx.notify();
    }

    /// An invisible layer over the window that lights up while folders are
    /// dragged over it. Dialogs paint above it, so an open one blocks a drop.
    pub(super) fn render_drop_target(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let accent = theme.accent;
        div()
            .absolute()
            .inset_0()
            .drag_over::<ExternalPaths>(move |style, _, _, _| {
                style
                    .border_2()
                    .border_color(accent)
                    .bg(accent.opacity(0.12))
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.open_folders(paths.paths().to_vec(), window, cx)
            }))
    }

    pub(super) fn render_add_repositories_dialog(
        state: &AddRepositoriesState,
        default_focus: &FocusHandle,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = state.selected().len();
        let all_selected = state.repos.iter().all(|r| r.selected || r.already_added);

        let rows = state.repos.iter().enumerate().map(|(ix, repo)| {
            let name = repo.path.file_name().unwrap_or(repo.path.as_os_str());
            let path = truncate_path_tail(&ui::display_path(&repo.path), PATH_MAX_CHARS);
            let detail = if repo.already_added {
                "Already in the sidebar".to_string()
            } else {
                path
            };
            let toggle = dialogs::render_toggle(
                ("found-repo", ix),
                name.to_string_lossy().into_owned(),
                repo.selected,
                repo.already_added,
                theme,
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(ui::TEXT_SM))
                    .text_color(theme.text_faint)
                    .child(detail.clone()),
            )
            .aria_description(detail);
            if repo.already_added {
                toggle
            } else {
                toggle.on_press(cx.listener(move |this, _, _, cx| {
                    this.update_found_repos(|repos| repos[ix].selected ^= true, cx)
                }))
            }
        });

        let list = div()
            .id("found-repos")
            .flex()
            .flex_col()
            .max_h(px(280.0))
            .overflow_y_scroll()
            .children(rows);

        let add = ui::button(
            "add-repositories-confirm",
            match selected {
                1 => "Add 1 Repository".to_string(),
                n => format!("Add {n} Repositories"),
            },
            ButtonVariant::Primary,
            theme,
        );
        // Only attach `default_focus` when the button is enabled: gpui
        // ignores `.tab_stop(false)` on any element that tracks an explicit
        // `FocusHandle`, which would leave a disabled confirm button in the
        // Tab order.
        let add = if selected > 0 {
            add.track_focus(default_focus).on_press(
                cx.listener(|this, _, window, cx| this.confirm_add_repositories(window, cx)),
            )
        } else {
            ui::disabled(add.opacity(0.4))
        };

        let body = div()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_12))
            .px(px(theme::SPACE_16))
            .py(px(theme::SPACE_12))
            .child(list)
            .when(state.cut_short, |this| {
                this.child(ui::inline_error(
                    "This folder is very large, so the search stopped early. Choose a smaller folder to see the rest.",
                    theme,
                ))
            })
            .child(
                ui::modal_footer(theme)
                    .child(
                        ui::button(
                            "add-repositories-toggle-all",
                            if all_selected { "Select None" } else { "Select All" },
                            ButtonVariant::Ghost,
                            theme,
                        )
                        .on_press(cx.listener(move |this, _, _, cx| {
                            this.update_found_repos(
                                |repos| {
                                    for repo in repos {
                                        if !repo.already_added {
                                            repo.selected = !all_selected;
                                        }
                                    }
                                },
                                cx,
                            )
                        })),
                    )
                    .child(
                        ui::button(
                            "add-repositories-cancel",
                            "Cancel",
                            ButtonVariant::Secondary,
                            theme,
                        )
                        .on_press(cx.listener(|this, _, window, cx| this.close_dialog(window, cx))),
                    )
                    .child(add),
            );

        let card = ui::modal_card(
            "add-repositories-dialog-card",
            "Add Repositories",
            DIALOG_WIDTH,
            theme,
        )
        .child(ui::modal_header(
            "Add Repositories",
            Some(&format!("{} found", state.repos.len())),
            theme,
        ))
        .child(body);
        present_modal("add-repositories-dialog", card, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::super::integration_tests::git;
    use super::*;

    fn temp_dir() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = wtm::platform::canonicalize(tmp.path()).unwrap();
        (tmp, base)
    }

    fn init_repo(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-b", "main"]);
        git(dir, &["commit", "--allow-empty", "-m", "init"]);
        dir.to_path_buf()
    }

    #[test]
    fn folder_inside_repo_with_submodule_opens_enclosing_repo() {
        let (_tmp, base) = temp_dir();
        let sub_origin = init_repo(&base.join("sub-origin"));
        let parent = init_repo(&base.join("parent"));

        git(
            &parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                sub_origin.to_str().unwrap(),
                "vendor/sub",
            ],
        );

        let vendor = parent.join("vendor");
        assert_eq!(
            resolve_folders(&[vendor]).unwrap(),
            Folders::One(parent.clone())
        );
        // A repository that merely sits inside another one is a project.
        let nested = init_repo(&parent.join("code/nested"));
        assert_eq!(
            resolve_folders(&[parent.join("code")]).unwrap(),
            Folders::One(nested)
        );
        // Choosing the submodule folder directly opens the submodule itself.
        let sub = parent.join("vendor/sub");
        assert_eq!(
            resolve_folders(std::slice::from_ref(&sub)).unwrap(),
            Folders::One(sub)
        );
    }

    #[test]
    fn search_deduplicates_linked_worktrees_and_skips_symlinks() {
        let (_tmp, base) = temp_dir();
        let code = base.join("code");
        let alpha = init_repo(&code.join("alpha"));
        let beta = init_repo(&code.join("beta"));

        // Linked worktree living beside the repos inside `code`.
        let wt = code.join("alpha-worktrees/feat");
        git(
            &alpha,
            &["worktree", "add", "-b", "feat", wt.to_str().unwrap()],
        );

        // Symlink loop and symlink to an outside repo must both be skipped.
        #[cfg(unix)]
        {
            let outside = init_repo(&base.join("outside"));
            std::os::unix::fs::symlink(&outside, code.join("linked-outside")).unwrap();
            std::os::unix::fs::symlink(&code, code.join("loop")).unwrap();
        }

        assert_eq!(
            resolve_folders(&[code]).unwrap(),
            Folders::Found {
                repos: vec![alpha, beta],
                cut_short: false,
            }
        );
    }

    #[test]
    fn budget_exact_fit_is_not_cut_short_and_overflow_stops_early() {
        let (_tmp, base) = temp_dir();
        let code = base.join("code");
        let a = init_repo(&code.join("a"));
        let b = init_repo(&code.join("b"));

        // `code` + `a` + `b` = 3 directories: budget 3 fits without cutting short.
        assert_eq!(
            resolve_folders_with_budget(std::slice::from_ref(&code), 3).unwrap(),
            Folders::Found {
                repos: vec![a.clone(), b.clone()],
                cut_short: false,
            }
        );

        // Adding a 3rd repo pushes total to 4 > budget 3 -> cut_short = true.
        let _c = init_repo(&code.join("c"));
        let Folders::Found { repos, cut_short } =
            resolve_folders_with_budget(std::slice::from_ref(&code), 3).unwrap()
        else {
            panic!("expected Found");
        };
        assert!(cut_short);
        assert_eq!(repos.len(), 2);

        // Budget exhausted with zero repos found explains why.
        let empty = base.join("wide");
        for i in 0..4 {
            std::fs::create_dir_all(empty.join(format!("d{i}"))).unwrap();
        }
        let err = resolve_folders_with_budget(&[empty], 2).unwrap_err();
        assert!(err.contains("stopped early"), "got: {err}");
    }

    #[test]
    fn missing_folder_and_plain_file_report_clear_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("gone");
        let err = resolve_folders(&[missing]).unwrap_err();
        assert!(err.contains("does not exist"), "got: {err}");

        let file = tmp.path().join("note.txt");
        std::fs::write(&file, "hello").unwrap();
        let err = resolve_folders(&[file]).unwrap_err();
        assert!(err.contains("is not a folder"), "got: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_subdirectory_is_skipped_while_unreadable_root_errors() {
        use std::os::unix::fs::PermissionsExt;

        let (_tmp, base) = temp_dir();
        let code = base.join("code");
        let alpha = init_repo(&code.join("alpha"));
        let secret = code.join("secret");
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Skip if running as root (mode 0o000 is still readable by root).
        let unreadable = std::fs::read_dir(&secret).is_err();
        if unreadable {
            assert_eq!(
                resolve_folders(std::slice::from_ref(&code)).unwrap(),
                Folders::One(alpha)
            );
            let err = resolve_folders(std::slice::from_ref(&secret)).unwrap_err();
            assert!(err.contains("could not read"), "got: {err}");
        }
        let _ = std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o755));
    }
}
